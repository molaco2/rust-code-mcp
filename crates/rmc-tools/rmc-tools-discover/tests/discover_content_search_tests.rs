// rmc-boundary: legacy-cargo
use crate::discover::test_support::*;
use crate::discover::*;
use crate::params::{ByContentParams, DiscoverRequest};

#[tokio::test]
async fn by_content_missing_bm25_auto_indexes_and_returns_hits() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn target() {}\n").unwrap();
    let backend = resolve_embedding_backend_for_mcp(None, temp.path()).unwrap();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let _cleanup = Bm25FixtureCleanup::new(&paths);
    assert!(!tantivy_exists(&paths));
    let locks = graph_runtime().workspace_locks().clone();
    let result = discover(
        DiscoverParams {
            workspace: temp.path().display().to_string(),
            request: DiscoverRequest::ByContent(ByContentParams {
                query: "target".to_string(),
                kind: ByContentKind::Text,
                scope: None,
                embedding_profile: None,
                include_tests: None,
                include_examples: None,
                filters: Default::default(),
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        graph_runtime(),
        &locks,
        None,
    )
    .await
    .expect("discover should auto-index missing BM25 and return hits");
    let body = text(&result);
    let json: serde_json::Value = serde_json::from_str(&body).expect("discover JSON");
    assert_eq!(
        json["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{body}"
    );
    assert!(
        json["data"]["candidates"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "auto-indexed BM25 must return hits on the first call: {body}"
    );
    assert!(
        tantivy_exists(&paths),
        "by_content(text) should auto-create the BM25 index"
    );
}

#[tokio::test]
async fn semantic_by_content_uses_graph_readiness_without_lancedb_or_bm25_build() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn target() {}\n").unwrap();
    let backend = resolve_embedding_backend_for_mcp(None, temp.path()).unwrap();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    remove_tantivy(&paths);
    assert!(!tantivy_exists(&paths));
    let locks = graph_runtime().workspace_locks().clone();
    let result = discover(
        DiscoverParams {
            workspace: temp.path().display().to_string(),
            request: DiscoverRequest::ByContent(ByContentParams {
                query: "target".to_string(),
                kind: ByContentKind::Semantic,
                scope: None,
                embedding_profile: None,
                include_tests: None,
                include_examples: None,
                filters: Default::default(),
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        graph_runtime(),
        &locks,
        None,
    )
    .await
    .expect("discover should return structured response");
    let body = text(&result);
    let json: serde_json::Value = serde_json::from_str(&body).expect("discover JSON");
    // On-point slice 2 (proposal 8.5, changed on purpose): the step of a semantic request builds
    // the graph and embeds the items, with the profile the request uses.
    assert_eq!(json["diagnostics"][0]["field"], "workspace", "{body}");
    assert_eq!(
        json["diagnostics"][0]["fix"],
        serde_json::json!({
            "tool": "workspace",
            "arguments": {
                "workspace": temp.path().display().to_string(),
                "action": "prepare",
                "embed_items": true,
                "embedding_profile": "local-cpu-small",
            }
        }),
        "{body}"
    );
    assert!(!body.contains("LanceDB"), "{body}");
    assert!(!body.contains("vector_chunk"), "{body}");
    assert!(
        !tantivy_exists(&paths),
        "semantic discover must not create a BM25 index"
    );
}

#[tokio::test]
async fn by_content_hybrid_never_fakes_hybrid_source() {
    // Degraded hybrid (no indexes at all in a fresh tempdir): no candidate may claim a hybrid
    // EFFECTIVE source. On-point slice 1 (proposal 7.1.5): the response no longer echoes the
    // requested mode (`mode_metadata.requested_mode`); the request names it. The text is compact
    // JSON (7.1.1).
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn target() {}\n").unwrap();
    let locks = graph_runtime().workspace_locks().clone();
    let result = discover(
        DiscoverParams {
            workspace: temp.path().display().to_string(),
            request: DiscoverRequest::ByContent(ByContentParams {
                query: "target".to_string(),
                kind: ByContentKind::Hybrid,
                scope: None,
                embedding_profile: None,
                include_tests: None,
                include_examples: None,
                filters: Default::default(),
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        graph_runtime(),
        &locks,
        None,
    )
    .await
    .expect("discover should return structured response");
    let body = text(&result);
    let json: serde_json::Value = serde_json::from_str(&body).expect("discover JSON");
    assert_eq!(json["v"], 2, "{body}");
    assert!(!body.contains("\"requested_mode\""), "{body}");
    assert!(!body.contains("\"source\": \"hybrid\""), "{body}");
    assert!(!body.contains("\"source\":\"hybrid\""), "{body}");
}

#[tokio::test]
async fn by_content_exact_literal_is_index_independent_and_honors_path_and_test_filters() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(temp.path().join("src")).unwrap();
    std::fs::create_dir_all(temp.path().join("tests")).unwrap();
    std::fs::write(
        temp.path().join("src/lib.rs"),
        "pub const VALUE: &str = \"a.b[c]\";\n",
    )
    .unwrap();
    std::fs::write(
        temp.path().join("tests/literal.rs"),
        "const VALUE: &str = \"a.b[c]\";\n",
    )
    .unwrap();
    let backend = resolve_embedding_backend_for_mcp(None, temp.path()).unwrap();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    assert!(!tantivy_exists(&paths));

    let result = discover(
        DiscoverParams {
            workspace: temp.path().display().to_string(),
            request: DiscoverRequest::ByContent(ByContentParams {
                query: "a.b[c]".to_string(),
                kind: ByContentKind::ExactLiteral,
                scope: None,
                embedding_profile: None,
                include_tests: None,
                include_examples: None,
                filters: crate::params::ByContentFilters {
                    path_contains: Some("tests/".to_string()),
                    test: Some(true),
                    ..Default::default()
                },
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        graph_runtime(),
        &graph_runtime().workspace_locks().clone(),
        None,
    )
    .await
    .expect("literal search");
    let body = text(&result);
    // On-point slice 1 (proposal 7.1.5): no echo of the requested mode or of the filters.
    assert!(!body.contains("\"requested_mode\""), "{body}");
    assert!(!body.contains("\"filters\""), "{body}");
    // An exact literal match is boolean (score 1.0): its `match` block carries no information
    // and is not sent; the request names the mode.
    assert!(!body.contains("\"match\""), "{body}");
    assert!(body.contains("tests/literal.rs"), "{body}");
    assert!(!body.contains("src/lib.rs"), "{body}");
    assert!(
        !tantivy_exists(&paths),
        "exact literal must not create an index"
    );
}

/// Removes the data-dir BM25 artifacts a fixture creates. Paths are keyed
/// by the unique temp workspace, so this cannot collide with other tests.
struct Bm25FixtureCleanup {
    tantivy_rel: rmc_workspace_fs::ArtifactRel,
}

impl Bm25FixtureCleanup {
    fn new(paths: &ProjectPaths) -> Self {
        let cleanup = Self {
            tantivy_rel: paths.tantivy_rel.clone(),
        };
        cleanup.clean();
        cleanup
    }

    fn clean(&self) {
        let _ = graph_runtime().remove_tantivy_root(&self.tantivy_rel);
    }
}

impl Drop for Bm25FixtureCleanup {
    fn drop(&mut self) {
        self.clean();
    }
}

async fn by_content_text(directory: &str, query: &str) -> CallToolResult {
    let locks = graph_runtime().workspace_locks().clone();
    discover(
        DiscoverParams {
            workspace: directory.to_string(),
            request: DiscoverRequest::ByContent(ByContentParams {
                query: query.to_string(),
                kind: ByContentKind::Text,
                scope: None,
                embedding_profile: None,
                include_tests: None,
                include_examples: None,
                filters: Default::default(),
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        graph_runtime(),
        &locks,
        None,
    )
    .await
    .expect("discover should return structured response")
}

#[tokio::test]
async fn by_content_stale_bm25_auto_refreshes_and_returns_fresh_hits() {
    let temp = tempfile::tempdir().expect("tempdir");
    std::fs::write(temp.path().join("lib.rs"), "pub fn target() {}\n").unwrap();
    let backend = resolve_embedding_backend_for_mcp(None, temp.path()).unwrap();
    let paths = ProjectPaths::from_directory(temp.path(), &backend);
    let _cleanup = Bm25FixtureCleanup::new(&paths);

    crate::index::index_codebase(
        crate::index::IndexCodebaseParams {
            directory: temp.path().display().to_string(),
            force_reindex: None,
            model: None,
            embedding_profile: None,
        },
        graph_runtime(),
        None,
        None,
    )
    .await
    .expect("index_codebase succeeds");
    std::fs::write(temp.path().join("added.rs"), "pub fn newly_added_fn() {}\n").unwrap();

    let result = by_content_text(&temp.path().display().to_string(), "newly_added_fn").await;
    let body = text(&result);
    let json: serde_json::Value = serde_json::from_str(&body).expect("discover JSON");
    assert_eq!(
        json["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{body}"
    );
    assert!(
        json["data"]["candidates"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "stale BM25 must auto-refresh and find the newly added symbol: {body}"
    );
}

fn explicit_discover_unit_inputs(ws: &std::path::Path) -> serde_json::Value {
    // Placeholder hash: `recapture_workspace_sources` re-hashes listed files process-free.
    let hash = [0u8; 32];
    serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "discover-auto-prep-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
        "units": [{
            "id": "disc-lib",
            "package_id": "disc_fixture@1",
            "package_name": "disc_fixture",
            "crate_name": "disc_fixture",
            "target_name": "disc_fixture",
            "target_kind": "lib",
            "source_root": "workspace",
            "root": "src/lib.rs",
            "edition": "2021",
            "target_triple": "x86_64-unknown-linux-gnu",
            "domain": "target",
            "cfg": [],
            "cfg_completeness": "complete",
            "features": [],
            "check_cfg": [],
            "semantic_options": {},
            "dependency_aliases": {},
            "sources": {"src/lib.rs": hash},
            "discovery": [],
            "generated": {
                "completeness": "complete",
                "environment": {},
                "sources": [],
                "host_outputs": {}
            }
        }],
        "declared_digest": null
    })
}

#[tokio::test]
async fn cold_discover_auto_prepares_process_free_and_respects_setup_journal_and_openrouter_gates()
{
    let _deny = rmc_runtime::deny_processes_for_test();
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let ws = base.join("ws");
    let artifacts = base.join("artifacts");
    let units = base.join("units.json");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir(&artifacts).unwrap();
    let source = "pub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { 2 }\n";
    std::fs::write(ws.join("src/lib.rs"), source).unwrap();
    std::fs::write(
        &units,
        serde_json::to_vec(&explicit_discover_unit_inputs(&ws)).unwrap(),
    )
    .unwrap();

    // 1. Missing UnitInputs returns SetupRequired naming rmc-input-capture with 0 subprocesses.
    let unconfigured_artifacts = base.join("artifacts-unconfigured");
    std::fs::create_dir(&unconfigured_artifacts).unwrap();
    let unconfigured = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&unconfigured_artifacts).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let missing_res = discover(
        DiscoverParams {
            workspace: ws.display().to_string(),
            request: DiscoverRequest::WorkspaceOverview(Default::default()),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        &unconfigured,
        unconfigured.workspace_locks(),
        Some(unconfigured.search_cache()),
    )
    .await
    .expect("unconfigured discover returns SetupRequired");
    let missing_json: serde_json::Value = serde_json::from_str(&text(&missing_res)).unwrap();
    assert_eq!(
        missing_json["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{missing_json}"
    );
    assert_eq!(
        missing_json["data"]["setup_action"], "capture_unit_inputs",
        "{missing_json}"
    );
    assert!(
        missing_json["diagnostics"][0]["capture_command"]
            .as_str()
            .is_some_and(|cmd| cmd.contains("rmc-input-capture")),
        "{missing_json}"
    );

    // 2. Pending `.rmc-journal` refuses cold discover cleanly and publishes nothing.
    let journal_artifacts = base.join("artifacts-journal");
    std::fs::create_dir(&journal_artifacts).unwrap();
    let journal_runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&journal_artifacts).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units.clone())),
    )
    .unwrap();
    let admitted = journal_runtime.admit_workspace(&ws).unwrap();
    let journal_dir = journal_artifacts.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        admitted.identity().device(),
        admitted.identity().inode()
    ));
    std::fs::create_dir_all(&journal_dir).unwrap();
    std::fs::write(journal_dir.join("journal"), "rmc-journal v3\n").unwrap();
    let journal_res = discover(
        DiscoverParams {
            workspace: ws.display().to_string(),
            request: DiscoverRequest::WorkspaceOverview(Default::default()),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        &journal_runtime,
        journal_runtime.workspace_locks(),
        Some(journal_runtime.search_cache()),
    )
    .await
    .expect("pending journal refuses cleanly");
    let journal_json: serde_json::Value = serde_json::from_str(&text(&journal_res)).unwrap();
    assert_eq!(
        journal_json["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{journal_json}"
    );
    assert_eq!(
        journal_json["data"]["code"], "recovery_required",
        "{journal_json}"
    );
    assert!(
        rmc_graph_store::open_current(&journal_runtime.workspace_graph_store(&admitted).unwrap())
            .unwrap()
            .is_none()
    );

    // 3. Valid UnitInputs: cold discover auto-builds process-free and returns hits immediately.
    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units)),
    )
    .unwrap()
    .with_profile_registry(rmc_tools_test_support::on_point_fixture::on_point_profile_registry());
    let ok_res = discover(
        DiscoverParams {
            workspace: ws.display().to_string(),
            request: DiscoverRequest::Lookup(crate::params::LookupParams {
                name: "disc_fixture::alpha".to_string(),
                fuzzy: false,
                scope: None,
                kind: None,
                min_score: None,
                include_tests: None,
                include_examples: None,
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        &runtime,
        runtime.workspace_locks(),
        Some(runtime.search_cache()),
    )
    .await
    .expect("cold discover auto-builds process-free");
    let ok_json: serde_json::Value = serde_json::from_str(&text(&ok_res)).unwrap();
    assert_eq!(
        ok_json["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{ok_json}"
    );
    assert_eq!(
        ok_json["data"]["candidates"][0]["qualified_name"],
        "disc_fixture::alpha"
    );

    // 4. OpenRouter profile remains strictly cost-gated across by_content(semantic), similar_to,
    //    and cluster (no API key required, no remote embedding calls attempted).
    for (label, request) in [
        (
            "by_content(semantic)",
            DiscoverRequest::ByContent(ByContentParams {
                query: "alpha".to_string(),
                kind: ByContentKind::Semantic,
                scope: None,
                embedding_profile: Some("openrouter-voyage-code-4".to_string()),
                include_tests: None,
                include_examples: None,
                filters: Default::default(),
            }),
        ),
        (
            "similar_to",
            DiscoverRequest::SimilarTo(crate::params::SimilarToParams {
                anchor: crate::params::NavigationTargetParams {
                    qualified_name: Some("disc_fixture::alpha".to_string()),
                    file: None,
                    byte_start: None,
                    byte_end: None,
                    line_start: None,
                    line_end: None,
                    node_id: None,
                },
                item_kind: None,
                threshold: None,
                max_results: Some(5),
                embedding_profile: Some("openrouter-voyage-code-4".to_string()),
                include_tests: None,
                include_examples: None,
                estimate_only: None,
                max_scan_items: None,
            }),
        ),
        (
            "cluster",
            DiscoverRequest::Cluster(crate::params::ClusterParams {
                substrate: crate::params::ClusterSubstrate::Items,
                item_kind: None,
                include_trivial_kinds: None,
                purpose: None,
                output_mode: None,
                scope: None,
                threshold: Some(0.7),
                max_cluster_size: None,
                top_k_per_node: None,
                cross_crate_only: None,
                embedding_profile: Some("openrouter-voyage-code-4".to_string()),
                include_derived: None,
                include_tests: None,
                include_examples: None,
                estimate_only: None,
                max_scan_items: None,
                max_scored_pairs: None,
                max_emitted_edges: None,
            }),
        ),
    ] {
        let res = discover(
            DiscoverParams {
                workspace: ws.display().to_string(),
                request,
                allow_stale_snapshot: None,
                include_coverage: None,
                pagination: Default::default(),
            },
            &runtime,
            runtime.workspace_locks(),
            Some(runtime.search_cache()),
        )
        .await
        .unwrap_or_else(|e| panic!("{label} must stay cost-gated without RPC error: {e:?}"));
        let body: serde_json::Value = serde_json::from_str(&text(&res)).unwrap();
        assert_eq!(
            body["status"],
            serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
            "{label}: {body}"
        );
        assert_eq!(
            body["diagnostics"][0]["kind"], "requires_item_embeddings",
            "{label}: {body}"
        );
        assert_eq!(
            body["diagnostics"][0]["embedding_profile"], "openrouter-voyage-code-4",
            "{label}: {body}"
        );
    }

    // 5. Structural source change (new file absent from captured UnitInputs) makes the graph stale:
    //    - graph-backed discover answers from the stale snapshot (changed on purpose in on-point
    //      slice 4b; it returned SetupRequired), and its `stale_answer` marker names the exact step:
    //      the rmc-input-capture command, its `--workspace` and `--output` paths, and the new file
    //      (0 subprocesses: the server never runs the capture);
    //    - text-only by_content still auto-refreshes BM25 and returns fresh hits without failing
    //      on the stale hypergraph snapshot.
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub mod extra;\npub fn alpha() -> u32 { 1 }\npub fn beta() -> u32 { 2 }\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("src/extra.rs"),
        "pub fn extra_symbol() -> u32 { 7 }\n",
    )
    .unwrap();
    let changed_res = discover(
        DiscoverParams {
            workspace: ws.display().to_string(),
            request: DiscoverRequest::WorkspaceOverview(Default::default()),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        &runtime,
        runtime.workspace_locks(),
        Some(runtime.search_cache()),
    )
    .await
    .expect("structural UnitInputs change answers stale");
    let changed_json: serde_json::Value = serde_json::from_str(&text(&changed_res)).unwrap();
    assert_eq!(
        changed_json["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{changed_json}"
    );
    let marker = changed_json["diagnostics"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["kind"] == "stale_answer"))
        .unwrap_or_else(|| panic!("a stale_answer marker: {changed_json}"));
    assert_eq!(marker["setup_action"], "capture_unit_inputs", "{marker}");
    let capture = &marker["capture"];
    assert_eq!(
        capture["command"],
        format!(
            "rmc-input-capture --workspace {} --output {}",
            capture["workspace"].as_str().unwrap_or_default(),
            capture["output"].as_str().unwrap_or_default()
        ),
        "{marker}"
    );
    assert_eq!(
        capture["new_files"],
        serde_json::json!(["src/extra.rs"]),
        "{marker}"
    );
    assert_eq!(marker["rebuild"]["state"], "blocked", "{marker}");
    assert_eq!(
        marker["rebuild"]["blocked_by"], "capture_unit_inputs",
        "{marker}"
    );
    assert_eq!(marker["rebuild"]["reason"], "sources_changed", "{marker}");
    assert!(marker.get("rebuild_blocked").is_none(), "{marker}");
    let changed_text = serde_json::to_string(&changed_json).unwrap();
    assert_eq!(
        changed_text.matches("rmc-input-capture").count(),
        1,
        "rmc-input-capture must appear exactly once: {changed_text}"
    );
    assert_eq!(
        changed_text.matches("src/extra.rs").count(),
        1,
        "new file src/extra.rs must appear exactly once: {changed_text}"
    );

    let text_over_stale_graph = discover(
        DiscoverParams {
            workspace: ws.display().to_string(),
            request: DiscoverRequest::ByContent(ByContentParams {
                query: "extra_symbol".to_string(),
                kind: ByContentKind::Text,
                scope: None,
                embedding_profile: None,
                include_tests: None,
                include_examples: None,
                filters: Default::default(),
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        &runtime,
        runtime.workspace_locks(),
        Some(runtime.search_cache()),
    )
    .await
    .expect("by_content(text) auto-refreshes BM25 even when hypergraph is stale");
    let text_json: serde_json::Value = serde_json::from_str(&text(&text_over_stale_graph)).unwrap();
    assert_eq!(
        text_json["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{text_json}"
    );
    assert!(
        text_json["data"]["candidates"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "fresh BM25 must return newly added file even while graph snapshot is stale: {text_json}"
    );

    // 6. Hybrid search for the same newly added symbol over the stale graph (changed UnitInputs)
    //    must degrade cleanly to the fresh BM25 hit as `status: "partial"` and explain why
    //    semantic search was unavailable (including rmc-input-capture guidance), never returning
    //    `status: "stale"` with zero candidates.
    let hybrid_over_stale_graph = discover(
        DiscoverParams {
            workspace: ws.display().to_string(),
            request: DiscoverRequest::ByContent(ByContentParams {
                query: "extra_symbol".to_string(),
                kind: ByContentKind::Hybrid,
                scope: None,
                embedding_profile: None,
                include_tests: None,
                include_examples: None,
                filters: Default::default(),
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        &runtime,
        runtime.workspace_locks(),
        Some(runtime.search_cache()),
    )
    .await
    .expect("hybrid discover should degrade to fresh BM25 hits when graph is stale");
    let hybrid_json: serde_json::Value =
        serde_json::from_str(&text(&hybrid_over_stale_graph)).unwrap();
    assert_eq!(
        hybrid_json["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": false }),
        "{hybrid_json}"
    );
    assert!(
        hybrid_json["data"]["candidates"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "degraded hybrid must preserve fresh BM25 keyword hits: {hybrid_json}"
    );
    let hybrid_diags = hybrid_json["diagnostics"]
        .as_array()
        .expect("hybrid diagnostics");
    assert!(
        hybrid_diags.iter().any(|diag| {
            diag["kind"] == "stale_snapshot"
                && diag["message"].as_str().is_some_and(|msg| {
                    msg.contains("stale_answer") && !msg.contains("rmc-input-capture")
                })
        }),
        "stale_snapshot must concisely point to stale_answer without repeating rmc-input-capture: {hybrid_json}"
    );
    assert!(
        hybrid_diags.iter().any(|diag| {
            diag["kind"] == "stale_answer"
                && diag["capture"]["command"]
                    .as_str()
                    .is_some_and(|cmd| cmd.contains("rmc-input-capture"))
        }),
        "stale_answer must carry the single capture command: {hybrid_json}"
    );
    assert!(
        hybrid_diags
            .iter()
            .any(|diag| diag["kind"] == "partial_coverage"),
        "degraded hybrid should report partial_coverage for the missing semantic leg: {hybrid_json}"
    );
    let hybrid_text = serde_json::to_string(&hybrid_json).unwrap();
    assert_eq!(
        hybrid_text.matches("rmc-input-capture").count(),
        1,
        "degraded hybrid must emit rmc-input-capture exactly once: {hybrid_text}"
    );
    assert!(
        hybrid_json.get("readiness").is_none(),
        "non-empty degraded hybrid should omit duplicate readiness block: {hybrid_json}"
    );
    // kNN fix 6.2: fallback candidate from the new file uses the v2 shape (`qualified_name`,
    // `item_kind`, `signature`, `details.resolved: false`, no multi-line `preview`).
    let extra_row = &hybrid_json["data"]["candidates"][0];
    assert!(
        extra_row["qualified_name"]
            .as_str()
            .is_some_and(|name| name.ends_with("extra_symbol")),
        "fallback row must have qualified_name: {extra_row}"
    );
    assert_eq!(extra_row["item_kind"], "function", "{extra_row}");
    assert_eq!(extra_row["details"]["resolved"], false, "{extra_row}");
    assert!(extra_row.get("preview").is_none(), "{extra_row}");
    assert!(extra_row["signature"].is_string(), "{extra_row}");
}

#[tokio::test]
async fn by_content_text_recovers_after_transient_storage_obstruction_without_reset() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let ws = base.join("ws");
    let artifacts = base.join("artifacts");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir(&artifacts).unwrap();
    std::fs::write(
        ws.join("src/lib.rs"),
        "pub fn storage_recovery_fn() -> u32 { 9 }\n",
    )
    .unwrap();

    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let bm25_paths =
        ProjectPaths::from_workspace(&admitted, &rmc_runtime::automatic_embedding_backend());
    let blocker = artifacts.join(bm25_paths.tantivy_rel.to_path_buf());
    std::fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    std::fs::write(&blocker, b"obstructed index dir").unwrap();

    let call = || {
        discover(
            DiscoverParams {
                workspace: ws.display().to_string(),
                request: DiscoverRequest::ByContent(ByContentParams {
                    query: "storage_recovery_fn".to_string(),
                    kind: ByContentKind::Text,
                    scope: None,
                    embedding_profile: None,
                    include_tests: None,
                    include_examples: None,
                    filters: Default::default(),
                }),
                allow_stale_snapshot: None,
                include_coverage: None,
                pagination: Default::default(),
            },
            &runtime,
            runtime.workspace_locks(),
            Some(runtime.search_cache()),
        )
    };

    let blocked_json: serde_json::Value =
        serde_json::from_str(&text(&call().await.unwrap())).unwrap();
    assert_eq!(
        blocked_json["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{blocked_json}"
    );

    // Remove the storage obstruction with unchanged source and NO search-cache reset.
    std::fs::remove_file(&blocker).unwrap();

    let recovered_json: serde_json::Value =
        serde_json::from_str(&text(&call().await.unwrap())).unwrap();
    assert_eq!(
        recovered_json["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{recovered_json}"
    );
    assert!(
        recovered_json["data"]["candidates"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "text discover must auto-recover once storage obstruction is cleared: {recovered_json}"
    );
}

#[tokio::test]
async fn by_content_broken_file_does_not_loop_bm25_rebuilds() {
    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let ws = base.join("ws");
    let artifacts = base.join("artifacts");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir(&artifacts).unwrap();
    std::fs::write(ws.join("src/lib.rs"), &[0xff, 0xfe, 0xfd]).unwrap();

    let runtime = rmc_runtime::RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();

    let call = || {
        discover(
            DiscoverParams {
                workspace: ws.display().to_string(),
                request: DiscoverRequest::ByContent(ByContentParams {
                    query: "repaired_fn".to_string(),
                    kind: ByContentKind::Text,
                    scope: None,
                    embedding_profile: None,
                    include_tests: None,
                    include_examples: None,
                    filters: Default::default(),
                }),
                allow_stale_snapshot: None,
                include_coverage: None,
                pagination: Default::default(),
            },
            &runtime,
            runtime.workspace_locks(),
            Some(runtime.search_cache()),
        )
    };

    // First call records the broken fingerprint in the loop guard and returns requires_setup.
    let first: serde_json::Value = serde_json::from_str(&text(&call().await.unwrap())).unwrap();
    assert_eq!(
        first["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{first}"
    );
    let second: serde_json::Value = serde_json::from_str(&text(&call().await.unwrap())).unwrap();
    assert_eq!(
        second["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{second}"
    );

    // Repair the file -> fingerprint changes -> loop guard clears and BM25 returns the hit.
    std::fs::write(ws.join("src/lib.rs"), "pub fn repaired_fn() -> u32 { 7 }\n").unwrap();
    let third: serde_json::Value = serde_json::from_str(&text(&call().await.unwrap())).unwrap();
    assert_eq!(
        third["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{third}"
    );
    assert!(
        third["data"]["candidates"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{third}"
    );
    assert!(
        !runtime
            .search_cache()
            .is_failed_bm25_fingerprint(admitted.identity(), "any"),
        "repaired workspace should leave loop guard clean"
    );
}
