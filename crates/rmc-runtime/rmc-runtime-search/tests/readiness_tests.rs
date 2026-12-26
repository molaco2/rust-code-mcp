// rmc-boundary: legacy-cargo
// rmc-boundary: test-tooling
use super::*;
use crate::project_paths::ProjectPaths;
use crate::test_support::{EvidenceFixture, evidence_guard, observe_evidence, single_item_model};
use rmc_graph_model::{EmbeddingRecord, EmbeddingUnitKind, INPUT_POLICY_VERSION, NodeId};
use rmc_graph_similarity::MissingPolicy;
use rmc_graph_store::{
    SCHEMA_VERSION, open_current, persist_complete_synthetic_model, test_graph_store,
    test_seed_legacy_v20_snapshot,
};
use rmc_workspace_fs::ArtifactRoot;

#[tokio::test]
async fn assess_reports_missing_when_no_snapshot() {
    let temp = tempfile::TempDir::new().expect("create temp dir");
    let backend = EmbeddingBackend::default();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let artifacts = tempfile::TempDir::new().expect("create artifact temp dir");
    let store = test_graph_store(artifacts.path(), temp.path()).unwrap();
    let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();

    let guard = evidence_guard(&store).await;

    let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
    let r = assess(&evidence, &backend);

    assert!(matches!(r.snapshot_state, SnapshotState::Missing));
    assert!(r.snapshot.is_none());
    assert_eq!(r.embedded_items_for_profile, 0);
    assert!(matches!(r.bm25_state, Bm25State::Missing));
    assert!(!r.bm25_available);
    assert!(r.knn_policy(MissingPolicy::ComputeAll).is_none());
    assert!(
        r.unavailable_reason()
            .unwrap()
            .contains("workspace(action=\"prepare\")")
    );
}

/// M-051 / PR-20: incompatible CURRENT is not reported as a blank "missing graph".
#[tokio::test]
async fn assess_reports_schema_mismatch_versions_and_recovery() {
    let temp = tempfile::TempDir::new().expect("create temp dir");
    let backend = EmbeddingBackend::default();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let artifacts = tempfile::TempDir::new().expect("create artifact temp dir");
    let store = test_graph_store(artifacts.path(), temp.path()).unwrap();
    test_seed_legacy_v20_snapshot(&store).unwrap();
    let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();

    let guard = evidence_guard(&store).await;

    let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
    let r = assess(&evidence, &backend);

    assert!(matches!(r.snapshot_state, SnapshotState::Missing));
    assert!(r.snapshot.is_none());
    assert!(r.knn_policy(MissingPolicy::ComputeAll).is_none());
    let reason = r.unavailable_reason().expect("reason");
    assert!(reason.contains("schema_version=20"), "{reason}");
    assert!(
        reason.contains(&format!("expected schema_version={SCHEMA_VERSION}")),
        "{reason}"
    );
    assert!(reason.contains("rebuild with this binary"), "{reason}");
    assert!(
        !reason.contains("no hypergraph snapshot"),
        "must not masquerade as a missing CURRENT: {reason}"
    );
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d.contains("schema_version=20")),
        "{:?}",
        r.diagnostics
    );
}

#[tokio::test]
async fn assess_tracks_bm25_freshness_via_merkle_snapshot() {
    let temp = tempfile::TempDir::new().expect("create temp dir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn probe() {}\n").unwrap();
    let backend = EmbeddingBackend::default();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let artifacts = tempfile::TempDir::new().expect("create artifact temp dir");
    let store = test_graph_store(artifacts.path(), temp.path()).unwrap();
    let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();

    // Absent: no tantivy index at the backend's path.
    let guard = evidence_guard(&store).await;
    let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
    let r = assess(&evidence, &backend);
    assert!(matches!(r.bm25_state, Bm25State::Missing));
    assert!(!r.bm25_available);

    // Fresh: a real index plus its capability-loaded source state.
    let tantivy_root = artifact_root
        .create_subroot(&paths.tantivy_rel)
        .unwrap()
        .handle();
    let mut indexer = rmc_indexing::indexing::UnifiedIndexer::for_bm25(
        std::path::Path::new("unused"),
        tantivy_root,
        None,
    )
    .await
    .expect("create tantivy index");
    indexer
        .index_workspace(&store.workspace(), false)
        .await
        .expect("index workspace");
    let guard = evidence_guard(&store).await;
    let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
    let r = assess(&evidence, &backend);
    assert!(matches!(r.bm25_state, Bm25State::Fresh));
    assert!(r.bm25_available);
    assert!(
        !r.diagnostics
            .iter()
            .any(|d| d
                .contains("workspace(action=\"prepare\", target=\"bm25\", force_rebuild=true)"))
    );

    // Stale: the workspace changes after the snapshot was captured.
    std::fs::write(temp.path().join("added.rs"), "pub fn added() {}\n").unwrap();
    let guard = evidence_guard(&store).await;
    let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
    let r = assess(&evidence, &backend);
    assert!(matches!(r.bm25_state, Bm25State::Stale));
    assert!(r.bm25_available, "a stale index still opens");
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d
                .contains("workspace(action=\"prepare\", target=\"bm25\", force_rebuild=true)")),
        "stale BM25 must name the reindex action: {:?}",
        r.diagnostics
    );
}

/// H-013 / PR-16 solo branch: force reindex publishes source-state and health stays
/// Fresh across repeated assessments (no multi-process CURRENT thrash).
#[tokio::test]
async fn force_reindex_keeps_bm25_fresh_across_repeated_assessments() {
    let temp = tempfile::TempDir::new().expect("create temp dir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn probe() {}\n").unwrap();
    let backend = EmbeddingBackend::default();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let artifacts = tempfile::TempDir::new().expect("create artifact temp dir");
    let store = test_graph_store(artifacts.path(), temp.path()).unwrap();
    let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();

    let tantivy_root = artifact_root
        .create_subroot(&paths.tantivy_rel)
        .unwrap()
        .handle();
    let mut indexer = rmc_indexing::indexing::UnifiedIndexer::for_bm25(
        std::path::Path::new("unused"),
        tantivy_root,
        None,
    )
    .await
    .expect("create tantivy index");
    indexer
        .index_workspace(&store.workspace(), true)
        .await
        .expect("force reindex");

    for i in 0..5 {
        let guard = evidence_guard(&store).await;
        let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
        let r = assess(&evidence, &backend);
        assert!(
            matches!(r.bm25_state, Bm25State::Fresh),
            "assessment {i} must stay Fresh after solo force reindex: {:?}",
            r.diagnostics
        );
        assert!(r.bm25_available);
    }
}

/// N-01: force reindex with CURRENT stamps semantic_graph_id; health stays Fresh
/// across spaced rechecks (matching graph id, not syntax-only None).
#[tokio::test]
async fn force_reindex_with_current_graph_keeps_bm25_fresh_with_matching_graph_id() {
    let temp = tempfile::TempDir::new().expect("create temp dir");
    std::fs::write(
        temp.path().join("Cargo.toml"),
        "[package]\nname = \"n01_probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir(temp.path().join("src")).unwrap();
    std::fs::write(temp.path().join("src/lib.rs"), "pub fn probe() {}\n").unwrap();
    // Content-level skip must not withhold the marker when other sources index cleanly.
    std::fs::write(
        temp.path().join("src/aws_key_fixture.rs"),
        r#"const AWS_KEY = "AKIAIOSFODNN7EXAMPLE";"#,
    )
    .unwrap();
    let backend = EmbeddingBackend::default();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let artifacts = tempfile::TempDir::new().expect("create artifact temp dir");
    let store = test_graph_store(artifacts.path(), temp.path()).unwrap();
    rmc_graph_build::build_and_persist(
        &store.workspace(),
        &store,
        rmc_graph_build::BuildOptions {
            force_rebuild: true,
            ..rmc_graph_build::BuildOptions::legacy_cargo()
        },
    )
    .expect("build CURRENT");
    let snapshot = open_current(&store).unwrap().expect("CURRENT after build");
    let graph_id = snapshot.graph_id().to_string();
    let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();

    let tantivy_root = artifact_root
        .create_subroot(&paths.tantivy_rel)
        .unwrap()
        .handle();
    let mut indexer = rmc_indexing::indexing::UnifiedIndexer::for_bm25(
        std::path::Path::new("unused"),
        tantivy_root.clone(),
        None,
    )
    .await
    .expect("create tantivy index");
    indexer
        .index_workspace_with_snapshot(&store.workspace(), Some(&snapshot), true)
        .await
        .expect("force reindex with CURRENT");
    drop(indexer);

    let published = rmc_indexing::indexing::read_workspace_index_state(&tantivy_root)
        .expect("read state")
        .expect("marker published after force reindex");
    assert_eq!(
        published.semantic_graph_id.as_deref(),
        Some(graph_id.as_str()),
        "marker must stamp CURRENT graph id"
    );

    for i in 0..3 {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let guard = evidence_guard(&store).await;
        let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
        let r = assess(&evidence, &backend);
        assert!(
            matches!(r.bm25_state, Bm25State::Fresh),
            "N-01 assessment {i} must stay Fresh with matching graph id: {:?}",
            r.diagnostics
        );
        assert!(r.bm25_available);
    }
}

/// I-05 / J-03 acceptance: after force reindex, BM25 stays Fresh across ≥5 assessments
/// spaced ≥2s apart, then a new process reopens the artifacts, reports Fresh, and finds a hit.
#[tokio::test]
async fn i05_bm25_fresh_across_spaced_rechecks_after_force_reindex() {
    if std::env::var_os("RMC_BM25_RESTART_CHILD").is_some() {
        let workspace = std::path::PathBuf::from(
            std::env::var_os("RMC_BM25_RESTART_WORKSPACE").expect("child workspace"),
        );
        let artifacts = std::path::PathBuf::from(
            std::env::var_os("RMC_BM25_RESTART_ARTIFACTS").expect("child artifacts"),
        );
        let backend = EmbeddingBackend::default();
        let paths = ProjectPaths::from_directory(&workspace, &backend);
        let store = test_graph_store(&artifacts, &workspace).unwrap();
        let artifact_root = ArtifactRoot::open(&artifacts).unwrap().handle();
        let guard = evidence_guard(&store).await;
        let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
        let readiness = assess(&evidence, &backend);
        assert!(matches!(readiness.bm25_state, Bm25State::Fresh));
        let search = rmc_indexing::indexing::open_bm25_search(
            artifact_root.open_subroot(&paths.tantivy_rel).unwrap(),
        )
        .unwrap();
        assert!(!search.search("probe", 5).unwrap().is_empty());
        return;
    }

    let temp = tempfile::TempDir::new().expect("create temp dir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn probe() {}\n").unwrap();
    let backend = EmbeddingBackend::default();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let artifacts = tempfile::TempDir::new().expect("create artifact temp dir");
    let store = test_graph_store(artifacts.path(), temp.path()).unwrap();
    let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();

    let tantivy_root = artifact_root
        .create_subroot(&paths.tantivy_rel)
        .unwrap()
        .handle();
    let mut indexer = rmc_indexing::indexing::UnifiedIndexer::for_bm25(
        std::path::Path::new("unused"),
        tantivy_root,
        None,
    )
    .await
    .expect("create tantivy index");
    indexer
        .index_workspace(&store.workspace(), true)
        .await
        .expect("force reindex");
    drop(indexer);

    for i in 0..5 {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        let guard = evidence_guard(&store).await;
        let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
        let r = assess(&evidence, &backend);
        assert!(
            matches!(r.bm25_state, Bm25State::Fresh),
            "I-05 assessment {i} must stay Fresh (≥2s spacing): {:?}",
            r.diagnostics
        );
        assert!(r.bm25_available);
    }

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("readiness::tests::i05_bm25_fresh_across_spaced_rechecks_after_force_reindex")
        .arg("--nocapture")
        .env("RMC_BM25_RESTART_CHILD", "1")
        .env("RMC_BM25_RESTART_WORKSPACE", temp.path())
        .env("RMC_BM25_RESTART_ARTIFACTS", artifacts.path())
        .status()
        .expect("spawn BM25 restart child");
    assert!(status.success(), "BM25 restart child must pass");
}

/// I-04: a foreign/mismatched semantic_graph_id with unchanged sources must Stale BM25
/// so graph-shaped chunks are not treated as Fresh after CURRENT moves.
#[tokio::test]
async fn foreign_semantic_graph_id_marks_bm25_stale_when_sources_unchanged() {
    let temp = tempfile::TempDir::new().expect("create temp dir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn probe() {}\n").unwrap();
    let backend = EmbeddingBackend::default();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let artifacts = tempfile::TempDir::new().expect("create artifact temp dir");
    let store = test_graph_store(artifacts.path(), temp.path()).unwrap();
    let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();

    let tantivy_root = artifact_root
        .create_subroot(&paths.tantivy_rel)
        .unwrap()
        .handle();
    let mut indexer = rmc_indexing::indexing::UnifiedIndexer::for_bm25(
        std::path::Path::new("unused"),
        tantivy_root.clone(),
        None,
    )
    .await
    .expect("create tantivy index");
    indexer
        .index_workspace(&store.workspace(), true)
        .await
        .expect("force reindex");

    let mut state = rmc_indexing::indexing::read_workspace_index_state(&tantivy_root)
        .expect("read state")
        .expect("marker published");
    let original_graph = state.semantic_graph_id.clone();
    state.semantic_graph_id = Some("foreign-multi-process-graph-id".into());
    assert_ne!(state.semantic_graph_id, original_graph);
    tantivy_root
        .publish_small_file_atomic(
            &rmc_workspace_fs::ArtifactRel::new(".rmc-source-state-v2.json").unwrap(),
            &serde_json::to_vec(&state).unwrap(),
        )
        .expect("rewrite marker with foreign graph id");

    let guard = evidence_guard(&store).await;

    let evidence = observe_evidence(&guard, &store, &paths, &artifact_root);
    let r = assess(&evidence, &backend);
    assert!(
        matches!(r.bm25_state, Bm25State::Stale),
        "mismatched semantic_graph_id must stale BM25 even when sources match: {:?}",
        r.diagnostics
    );
    assert!(r.bm25_available, "stale index still opens");
}

#[test]
fn requested_policy_maps_allow_full_embed() {
    assert!(matches!(
        requested_missing_policy(Some(true)),
        MissingPolicy::ComputeAll
    ));
    assert!(matches!(
        requested_missing_policy(None),
        MissingPolicy::Auto { max_missing } if max_missing == MAX_AUTO_EMBED
    ));
    assert!(matches!(
        requested_missing_policy(Some(false)),
        MissingPolicy::Auto { max_missing } if max_missing == MAX_AUTO_EMBED
    ));
}

#[test]
fn discover_missing_policy_auto_embeds_local_and_cost_gates_openrouter() {
    let local_cpu = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    assert!(matches!(
        discover_missing_policy(&local_cpu),
        MissingPolicy::Auto { max_missing } if max_missing == MAX_AUTO_EMBED
    ));
    let local_gpu = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    assert!(matches!(
        discover_missing_policy(&local_gpu),
        MissingPolicy::Auto { max_missing } if max_missing == MAX_AUTO_EMBED
    ));
    use rmc_engine_embeddings::{self as emb, CostPolicy as C, EmbeddingRuntime as R};
    for (rt, url, cost, expect_cached_only) in [
        (R::OpenRouter, None, C::Metered, true),
        (
            R::OpenAiCompatible,
            Some("https://api.example.com/v1"),
            C::Metered,
            true,
        ),
        (
            R::OpenAiCompatible,
            Some("http://127.0.0.1:11434/v1"),
            C::Unmetered,
            false,
        ),
    ] {
        let mut p = emb::EmbeddingProfile::parse("local-gpu-small").unwrap();
        p.runtime = rt;
        p.local_loader = None;
        p.remote = url.map(|raw| emb::RemoteEndpointSpec {
            endpoint: Some(emb::CanonicalEndpoint::parse(raw, true).unwrap()),
            auth: emb::RemoteAuth::None,
            dimensions: emb::DimensionWirePolicy::Omit,
            encoding_format: None,
            cost,
        });
        let policy = discover_missing_policy(&EmbeddingBackend::from_profile(p));
        assert_eq!(
            matches!(policy, MissingPolicy::CachedOnly),
            expect_cached_only
        );
    }
}

#[test]
fn cost_gate_diagnostic_only_when_gated() {
    let mut stats = rmc_graph_similarity::KnnStats {
        total_candidates: 1000,
        cached_candidates: 700,
        missing_candidates: 300,
        embedded_candidates: 0,
        scored_items: 700,
        gated_to_cached_only: true,
        excluded_by_role: rmc_graph_similarity::ExcludedByRole::default(),
        unknown_role_items: 0,
        query_vector: rmc_graph_similarity::QueryVectorSource::NotNeeded,
    };
    let diag = cost_gate_diagnostic(&stats).expect("gated stats produce a diagnostic");
    assert!(diag.contains("300 embedding units missing"));
    assert!(diag.contains("allow_full_embed=true"));

    stats.gated_to_cached_only = false;
    assert!(cost_gate_diagnostic(&stats).is_none());
}

#[test]
fn count_profile_rows_counts_only_active_profile_rows() {
    // Two profiles whose `.identity()` (and dimension) differ, so a row
    // written for one must NOT be counted for the other.
    let backend_a = EmbeddingBackend::from_profile_name("local-cpu-small")
        .expect("local-cpu-small profile resolves");
    let backend_b = EmbeddingBackend::from_profile_name("local-gpu-small")
        .expect("local-gpu-small profile resolves");

    // Build a real snapshot through the public rmc_graph_store API, mirroring
    // the CacheFixture recipe in rmc-graph-similarity's cache.rs tests.
    let workspace_root = tempfile::TempDir::new().expect("create temp workspace");
    let workspace_root = workspace_root.path().to_path_buf();
    let source = "pub fn answer() -> i32 { 42 }";
    let source_path = workspace_root.join("src/lib.rs");
    std::fs::create_dir_all(source_path.parent().expect("source parent exists")).unwrap();
    std::fs::write(&source_path, source).unwrap();

    let data_root = workspace_root.join("graphs");

    let node_id = NodeId::from_components(&["workspace", "crate", "item"]);
    let model = single_item_model(&workspace_root, source.len() as u32, node_id, "item");
    let store = test_graph_store(&data_root, &workspace_root).unwrap();
    persist_complete_synthetic_model(&store, "readiness-count-test", &model).unwrap();
    let snap = open_current(&store).unwrap().expect("snapshot opens");

    // Write one cached embedding unit set for each profile's identity,
    // each sized to its own backend dimension.
    let put_rows = |backend: &EmbeddingBackend| {
        let inputs = {
            let render_context =
                rmc_graph_similarity::EmbeddingRenderContext::from_snapshot(&snap, backend);
            let rtxn = snap.read_txn().unwrap();
            let node = snap.node_by_id(&rtxn, node_id).unwrap().unwrap();
            render_context.embedding_inputs(&rtxn, &node).unwrap()
        };
        let records = inputs
            .into_iter()
            .map(|input| {
                (
                    node_id,
                    EmbeddingRecord {
                        input_hash: input.input_hash,
                        embedder_version: backend.identity(),
                        input_policy_version: INPUT_POLICY_VERSION,
                        unit_kind: input.unit_kind,
                        unit_ordinal: input.unit_ordinal,
                        split_part: input.split_part,
                        split_total: input.split_total,
                        truncated: input.truncated,
                        vector: vec![0.0; backend.dim()],
                        generated_at_unix: 0,
                    },
                )
            })
            .collect::<Vec<_>>();
        snap.write_embeddings(&records).unwrap();
    };
    put_rows(&backend_a);
    put_rows(&backend_b);

    let (embedded_items_for_profile, total_eligible_items) =
        count_profile_rows(&snap, &backend_a).expect("count_profile_rows succeeds");

    assert_eq!(
        embedded_items_for_profile, 1,
        "only profile A's row should be counted; profile B's row must be ignored"
    );
    assert_eq!(
        total_eligible_items, 1,
        "the single item node (item_kind+file+span) is the only eligible item"
    );

    drop(snap);
    let _ = std::fs::remove_dir_all(&workspace_root);
}

#[test]
fn count_profile_rows_requires_all_split_units_for_a_node() {
    let mut backend = EmbeddingBackend::from_profile_name("local-cpu-small")
        .expect("local-cpu-small profile resolves");
    backend.max_len = 24;

    let workspace_root = tempfile::TempDir::new().expect("create temp workspace");
    let workspace_root = workspace_root.path().to_path_buf();
    let source = format!(
        "pub fn big() {{\n{}\n}}",
        (0..80)
            .map(|idx| format!("let value_{idx} = {idx};"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let source_path = workspace_root.join("src/lib.rs");
    std::fs::create_dir_all(source_path.parent().expect("source parent exists")).unwrap();
    std::fs::write(&source_path, &source).unwrap();

    let data_root = workspace_root.join("graphs");
    let node_id = NodeId::from_components(&["workspace", "crate", "big"]);
    let model = single_item_model(&workspace_root, source.len() as u32, node_id, "big");
    let store = test_graph_store(&data_root, &workspace_root).unwrap();
    persist_complete_synthetic_model(&store, "readiness-split-count-test", &model).unwrap();
    let snap = open_current(&store).unwrap().expect("snapshot opens");

    let inputs = {
        let render_context =
            rmc_graph_similarity::EmbeddingRenderContext::from_snapshot(&snap, &backend);
        let rtxn = snap.read_txn().unwrap();
        let node = snap.node_by_id(&rtxn, node_id).unwrap().unwrap();
        render_context.embedding_inputs(&rtxn, &node).unwrap()
    };
    assert!(
        inputs.len() > 2,
        "fixture should emit split units + summary"
    );
    assert_eq!(
        inputs.last().expect("summary unit").unit_kind,
        EmbeddingUnitKind::Signature
    );
    assert!(
        inputs[..inputs.len() - 1]
            .iter()
            .all(|input| input.unit_kind == EmbeddingUnitKind::SplitBody)
    );

    let write_inputs = |inputs: &[rmc_graph_similarity::EmbeddingInput]| {
        let records = inputs
            .iter()
            .map(|input| {
                (
                    node_id,
                    EmbeddingRecord {
                        input_hash: input.input_hash,
                        embedder_version: backend.identity(),
                        input_policy_version: INPUT_POLICY_VERSION,
                        unit_kind: input.unit_kind,
                        unit_ordinal: input.unit_ordinal,
                        split_part: input.split_part,
                        split_total: input.split_total,
                        truncated: input.truncated,
                        vector: vec![0.0; backend.dim()],
                        generated_at_unix: 0,
                    },
                )
            })
            .collect::<Vec<_>>();
        snap.write_embeddings(&records).unwrap();
    };

    write_inputs(&inputs[..1]);
    let (embedded_items_for_profile, total_eligible_items) =
        count_profile_rows(&snap, &backend).expect("partial count succeeds");
    assert_eq!(total_eligible_items, 1);
    assert_eq!(
        embedded_items_for_profile, 0,
        "a single split row must not count as an embedded item"
    );

    write_inputs(&inputs[1..]);
    let (embedded_items_for_profile, total_eligible_items) =
        count_profile_rows(&snap, &backend).expect("complete count succeeds");
    assert_eq!(total_eligible_items, 1);
    assert_eq!(embedded_items_for_profile, 1);

    drop(snap);
    let _ = std::fs::remove_dir_all(&workspace_root);
}

// ---- P10 10.08–10.12: one evidence per request ----

/// 10.08/10.09: one request opens CURRENT once and hashes the workspace once, although its graph
/// readiness, its BM25 readiness (whose current state needs the snapshot's freshness) and a
/// repeated fingerprint query all use that snapshot. Before P10, `assess` opened CURRENT twice
/// and computed the manifest fingerprint twice (once more inside the BM25 current state).
#[tokio::test]
async fn one_request_opens_current_once_and_fingerprints_once() {
    let fixture = EvidenceFixture::new();
    fixture.index_with_current().await;

    let before = rmc_graph_store::store_read_counts();
    let source_before = rmc_graph_store::source_read_counts();
    let guard = fixture.guard().await;
    let evidence = fixture.evidence(&guard);
    let readiness = assess(&evidence, &fixture.backend);
    let bm25 = assess_bm25_state(&evidence);
    assert!(evidence.fingerprint().expect("a snapshot").is_ok());
    let used = rmc_graph_store::store_read_counts() - before;

    assert_eq!(
        used,
        rmc_graph_store::StoreReadCounts {
            opens: 1,
            fingerprints: 1
        }
    );
    assert_eq!(
        rmc_graph_store::source_read_counts() - source_before,
        rmc_graph_store::SourceReadCounts {
            walks: 1,
            files: 1,
            bytes: "pub fn answer() -> i32 { 42 }\n".len()
        },
        "BM25 and graph share the physical source read, not only the fingerprint counter"
    );
    assert!(readiness.is_fresh(), "{:?}", readiness.diagnostics);
    assert_eq!(
        bm25,
        Bm25State::Fresh,
        "the BM25 current state was computed against the fresh snapshot"
    );
    assert_eq!(readiness.bm25_state, Bm25State::Fresh);
    assert_eq!(
        readiness.snapshot.map(OpenedSnapshot::graph_id),
        evidence.graph_id()
    );

    // The compatibility BM25 entry point also captures the graph fingerprint on its own.
    let before = rmc_graph_store::store_read_counts();
    rmc_indexing::indexing::current_workspace_index_state_with_snapshot(
        &fixture.store.workspace(),
        evidence.snapshot(),
        &rmc_indexing::indexing::EditionSource::None,
    )
    .unwrap();
    assert_eq!(
        (rmc_graph_store::store_read_counts() - before).fingerprints,
        1
    );
}

/// An evidence without a BM25 observation (observe) opens once and hashes only on first use.
#[tokio::test]
async fn evidence_without_bm25_hashes_only_when_asked() {
    let fixture = EvidenceFixture::new();
    let guard = crate::WorkspaceLockRegistry::new()
        .lock_shared_root(&fixture.store.workspace(), fixture.workspace.path())
        .await;
    let before = rmc_graph_store::store_read_counts();
    let evidence =
        ReadinessEvidence::observe_store(&guard, &fixture.store, None, SessionEvidence::fresh());
    assert_eq!(
        rmc_graph_store::store_read_counts() - before,
        rmc_graph_store::StoreReadCounts {
            opens: 1,
            fingerprints: 0
        }
    );
    assert_eq!(assess_bm25_state(&evidence), Bm25State::Missing);
    for _ in 0..3 {
        assert!(evidence.fingerprint().expect("a snapshot").is_ok());
    }
    assert_eq!(
        rmc_graph_store::store_read_counts() - before,
        rmc_graph_store::StoreReadCounts {
            opens: 1,
            fingerprints: 1
        }
    );
}

/// Observation failures keep their mapping: an open failure is Missing with the store error; an
/// unreadable workspace fingerprint is Stale with an empty current fingerprint (never Fresh) and
/// makes BM25 Stale; a missing source-state marker is Stale; no index is Missing.
#[tokio::test]
async fn observation_failures_never_become_fresh() {
    use std::os::unix::ffi::OsStrExt;
    let fixture = EvidenceFixture::new();
    let guard = fixture.guard().await;
    let evidence = fixture.evidence(&guard);
    assert_eq!(assess_bm25_state(&evidence), Bm25State::Missing, "no index");

    fixture.index_with_current().await;
    // A `.rs` input whose name is not UTF-8: the Cargo-mode fingerprint walk refuses it.
    let bad = fixture
        .workspace
        .path()
        .join(std::ffi::OsStr::from_bytes(b"src/bad\xff.rs"));
    std::fs::write(&bad, "pub fn bad() {}\n").unwrap();
    let guard = fixture.guard().await;
    let evidence = fixture.evidence(&guard);
    assert!(evidence.fingerprint().expect("a snapshot").is_err());
    let readiness = assess(&evidence, &fixture.backend);
    assert!(matches!(&readiness.snapshot_state,
            SnapshotState::Stale { current_fingerprint, .. } if current_fingerprint.is_empty()));
    assert!(
        readiness
            .diagnostics
            .iter()
            .any(|d| d.contains("could not compute the workspace fingerprint")),
        "{:?}",
        readiness.diagnostics
    );
    assert!(readiness.knn_policy(MissingPolicy::ComputeAll).is_none());
    assert_eq!(
        readiness.bm25_state,
        Bm25State::Stale,
        "a failed fingerprint never proves BM25 fresh"
    );
    std::fs::remove_file(&bad).unwrap();

    let tantivy_root = fixture
        .artifact_root
        .open_subroot(&fixture.paths.tantivy_rel)
        .unwrap();
    tantivy_root
        .remove_file(&rmc_workspace_fs::ArtifactRel::new(".rmc-source-state-v2.json").unwrap())
        .unwrap();
    let guard = fixture.guard().await;
    let evidence = fixture.evidence(&guard);
    assert_eq!(assess_bm25_state(&evidence), Bm25State::Stale, "no marker");
    assert!(
        assess(&evidence, &fixture.backend).is_fresh(),
        "the graph stays fresh"
    );

    test_seed_legacy_v20_snapshot(&fixture.store).unwrap();
    let guard = fixture.guard().await;
    let evidence = fixture.evidence(&guard);
    assert!(evidence.snapshot_result().is_err());
    let readiness = assess(&evidence, &fixture.backend);
    assert!(matches!(readiness.snapshot_state, SnapshotState::Missing));
    assert!(
        readiness.diagnostics[0].contains("schema_version=20"),
        "{:?}",
        readiness.diagnostics
    );
}

/// A republish between two requests changes the evidence. A historical snapshot can retain its
/// revision, but the earlier freshness evidence is dropped with its guard before the republish.
#[tokio::test]
async fn a_republish_between_two_requests_changes_the_evidence() {
    let fixture = EvidenceFixture::new();
    let first_guard = fixture.guard().await;
    let first = fixture.evidence(&first_guard);
    let first_id = first.graph_id().expect("CURRENT").to_string();
    let historical = first.snapshot().unwrap().clone();
    drop(first);
    drop(first_guard);

    let republished = fixture.publish("renamed");
    assert_ne!(republished, first_id);
    let second_guard = fixture.guard().await;
    let second = fixture.evidence(&second_guard);
    assert_eq!(second.graph_id(), Some(republished.as_str()));

    let lookup = |snapshot: &OpenedSnapshot, name: &str| {
        snapshot.lookup_by_qualified_name(name).unwrap().is_some()
    };
    assert_eq!(historical.graph_id(), first_id);
    assert!(lookup(&historical, "crate::answer") && !lookup(&historical, "crate::renamed"));
    assert!(
        lookup(second.snapshot().unwrap(), "crate::renamed")
            && !lookup(second.snapshot().unwrap(), "crate::answer")
    );
}

/// 10.10–10.12: a snapshot read binds the evidence to its guard; what a response renders comes
/// from the evidence's snapshot, so its graph id is the evidence's. A guard of another workspace
/// is refused.
#[tokio::test]
async fn snapshot_read_binds_the_evidence_to_its_guard() {
    let fixture = EvidenceFixture::new();
    let registry = crate::WorkspaceLockRegistry::new();
    let guard = registry
        .lock_shared_root(&fixture.store.workspace(), fixture.workspace.path())
        .await;
    let evidence =
        ReadinessEvidence::observe_store(&guard, &fixture.store, None, SessionEvidence::fresh());
    let graph_id = evidence.graph_id().expect("CURRENT").to_string();
    let read = SnapshotRead::new(&guard, evidence).expect("same root");
    let readiness = read.assess(&fixture.backend);
    let rendered = readiness.snapshot.expect("snapshot");
    assert_eq!(rendered.graph_id(), graph_id);
    assert!(
        std::ptr::eq(rendered, read.snapshot().unwrap()),
        "the response reads the evidence's one snapshot"
    );

    let other = tempfile::TempDir::new().unwrap();
    let other_root = rmc_workspace_fs::WorkspaceRoot::open(other.path())
        .unwrap()
        .handle();
    let other_guard = registry.lock_shared_root(&other_root, other.path()).await;
    let evidence =
        ReadinessEvidence::observe_store(&guard, &fixture.store, None, SessionEvidence::fresh());
    assert!(SnapshotRead::new(&other_guard, evidence).is_err());

    let same_root_guard = registry
        .lock_shared_root(&fixture.store.workspace(), fixture.workspace.path())
        .await;
    let evidence =
        ReadinessEvidence::observe_store(&guard, &fixture.store, None, SessionEvidence::fresh());
    assert_eq!(guard.identity(), same_root_guard.identity());
    assert!(
        SnapshotRead::new(&same_root_guard, evidence).is_err(),
        "same root is not the same acquisition"
    );
}

#[tokio::test]
async fn assess_without_embeddings_checks_graph_and_bm25_without_probing_embeddings() {
    let fixture = EvidenceFixture::new();
    fixture.index_with_current().await;

    // Seed cached embedding rows for `fixture.backend` to prove
    // `assess_without_embeddings` never invokes `count_profile_rows`.
    let item_id = NodeId::from_components(&["workspace", "crate", "answer"]);
    let snap = open_current(&fixture.store).unwrap().expect("snapshot");
    let inputs = {
        let render_context =
            rmc_graph_similarity::EmbeddingRenderContext::from_snapshot(&snap, &fixture.backend);
        let rtxn = snap.read_txn().unwrap();
        let node = snap.node_by_id(&rtxn, item_id).unwrap().unwrap();
        render_context.embedding_inputs(&rtxn, &node).unwrap()
    };
    let records: Vec<_> = inputs
        .into_iter()
        .map(|input| {
            (
                item_id,
                EmbeddingRecord {
                    input_hash: input.input_hash,
                    embedder_version: fixture.backend.identity(),
                    input_policy_version: INPUT_POLICY_VERSION,
                    unit_kind: input.unit_kind,
                    unit_ordinal: input.unit_ordinal,
                    split_part: input.split_part,
                    split_total: input.split_total,
                    truncated: input.truncated,
                    vector: vec![0.0; fixture.backend.dim()],
                    generated_at_unix: 0,
                },
            )
        })
        .collect();
    snap.write_embeddings(&records).unwrap();
    drop(snap);

    // 1. Fresh snapshot + Fresh BM25 via backend-free `from_workspace_bm25`.
    let bm25_paths = ProjectPaths::from_workspace_bm25(&fixture.store.workspace());
    let guard = fixture.guard().await;
    let evidence = observe_evidence(&guard, &fixture.store, &bm25_paths, &fixture.artifact_root);
    let read = SnapshotRead::new(&guard, evidence).expect("snapshot read");
    let reads_before = rmc_graph_store::source_read_counts();
    let no_emb = read.assess_without_embeddings();
    let reads_after = rmc_graph_store::source_read_counts();

    assert!(no_emb.is_fresh(), "{:?}", no_emb.diagnostics);
    assert!(no_emb.snapshot.is_some());
    assert_eq!(no_emb.bm25_state, Bm25State::Fresh);
    assert!(no_emb.bm25_available);
    assert!(no_emb.diagnostics.is_empty(), "{:?}", no_emb.diagnostics);
    assert_eq!(
        (
            no_emb.embedded_items_for_profile,
            no_emb.total_eligible_items
        ),
        (0, 0),
        "assess_without_embeddings must not run count_profile_rows"
    );
    assert_eq!(
        reads_after - reads_before,
        rmc_graph_store::SourceReadCounts::default(),
        "assess_without_embeddings must not read source bytes for embedding coverage"
    );
    let with_emb = read.assess(&fixture.backend);
    assert_eq!(
        (
            with_emb.embedded_items_for_profile,
            with_emb.total_eligible_items
        ),
        (1, 1),
        "assess(&backend) sees the seeded cached embedding row"
    );
    drop(read);
    drop(guard);

    // 2. Stale snapshot reports Stale graph/BM25 without embedding diagnostics.
    std::fs::write(
        fixture.workspace.path().join("src/lib.rs"),
        "pub fn answer() -> i32 { 99 }\n",
    )
    .unwrap();
    let guard = fixture.guard().await;
    let evidence = observe_evidence(&guard, &fixture.store, &bm25_paths, &fixture.artifact_root);
    let read = SnapshotRead::new(&guard, evidence).unwrap();
    let stale = read.assess_without_embeddings();
    assert!(matches!(stale.snapshot_state, SnapshotState::Stale { .. }));
    assert_eq!(stale.bm25_state, Bm25State::Stale);
    assert_eq!(
        (stale.embedded_items_for_profile, stale.total_eligible_items),
        (0, 0)
    );
    assert!(
        stale
            .diagnostics
            .iter()
            .all(|d| !d.contains("embedding unit coverage")),
        "stale backend-free assess must omit embedding coverage diagnostics: {:?}",
        stale.diagnostics
    );
    drop(read);
    drop(guard);

    // 3. Schema mismatch surfaces `schema_version=20` via `unavailable_reason`.
    test_seed_legacy_v20_snapshot(&fixture.store).unwrap();
    let guard = fixture.guard().await;
    let evidence = observe_evidence(&guard, &fixture.store, &bm25_paths, &fixture.artifact_root);
    let read = SnapshotRead::new(&guard, evidence).unwrap();
    let mismatch = read.assess_without_embeddings();
    assert!(matches!(mismatch.snapshot_state, SnapshotState::Missing));
    assert!(mismatch.snapshot.is_none());
    assert_eq!(
        (
            mismatch.embedded_items_for_profile,
            mismatch.total_eligible_items
        ),
        (0, 0)
    );
    let reason = mismatch
        .unavailable_reason()
        .expect("schema mismatch reason");
    assert!(reason.contains("schema_version=20"), "{reason}");
    drop(read);
    drop(guard);

    // 4. Missing snapshot reports Missing cleanly without any backend.
    let empty_ws = tempfile::TempDir::new().expect("create empty temp workspace");
    let empty_art = tempfile::TempDir::new().expect("create empty artifact dir");
    let empty_store = test_graph_store(empty_art.path(), empty_ws.path()).unwrap();
    let empty_root = ArtifactRoot::open(empty_art.path()).unwrap().handle();
    let empty_paths = ProjectPaths::from_workspace_bm25(&empty_store.workspace());
    let empty_guard = evidence_guard(&empty_store).await;
    let empty_ev = observe_evidence(&empty_guard, &empty_store, &empty_paths, &empty_root);
    let empty_read = SnapshotRead::new(&empty_guard, empty_ev).unwrap();
    let missing = empty_read.assess_without_embeddings();
    assert!(matches!(missing.snapshot_state, SnapshotState::Missing));
    assert!(missing.snapshot.is_none());
    assert_eq!(missing.bm25_state, Bm25State::Missing);
    assert_eq!(
        (
            missing.embedded_items_for_profile,
            missing.total_eligible_items
        ),
        (0, 0)
    );
}

#[tokio::test]
async fn bm25_health_monitor_reuses_single_observed_handle() {
    let fixture = EvidenceFixture::new();
    let guard = fixture.guard().await;
    let missing_ev = fixture.evidence(&guard);
    assert!(missing_ev.bm25_health_monitor().is_none());
    drop(missing_ev);
    drop(guard);

    fixture.index_with_current().await;
    let guard = fixture.guard().await;
    let fresh_ev = fixture.evidence(&guard);
    let monitor = fresh_ev
        .bm25_health_monitor()
        .expect("opened BM25 handle must be reusable for health");
    let health = monitor.check_health().await;
    assert_eq!(
        health.bm25.status,
        rmc_indexing::monitoring::Status::Healthy
    );
    drop(fresh_ev);
    drop(guard);

    // Without source-state marker, handle still opens (NoMarker) and stays reusable.
    let tantivy_root = fixture
        .artifact_root
        .open_subroot(&fixture.paths.tantivy_rel)
        .unwrap();
    tantivy_root
        .remove_file(&rmc_workspace_fs::ArtifactRel::new(".rmc-source-state-v2.json").unwrap())
        .unwrap();
    let guard = fixture.guard().await;
    let stale_ev = fixture.evidence(&guard);
    assert_eq!(assess_bm25_state(&stale_ev), Bm25State::Stale);
    assert!(stale_ev.bm25_health_monitor().is_some());
}
