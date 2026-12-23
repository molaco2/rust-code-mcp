use super::test_support::*;
use super::*;

/// TM-01: a valid observe against a workspace that never published a snapshot is expected
/// runtime state — a normal tool result carrying the shared `requires_setup` fields, never a
/// transport-level `McpError`.
#[tokio::test]
async fn observe_missing_snapshot_returns_requires_setup_result() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");

    let result = observe(
        ObserveParams {
            workspace: temp.path().display().to_string(),
            request: ObserveRequest::Goto(GotoParams {
                target: NavigationTargetParams {
                    qualified_name: Some("missing::Thing".to_string()),
                    file: None,
                    byte_start: None,
                    byte_end: None,
                    line_start: None,
                    line_end: None,
                    node_id: None,
                },
                budget: None,
                allow_stale_snapshot: None,
                exports_consumer: None,
                exports_kind: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect("a missing snapshot is a tool result, not a transport error");

    assert_ne!(
        result.is_error,
        Some(true),
        "setup state is not an error result"
    );
    let body = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(result));
    assert_eq!(
        body["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false })
    );
    assert_eq!(
        body["setup_action"],
        serde_json::json!({
            "tool": "workspace",
            "arguments": {
                "workspace": temp.path().display().to_string(),
                "action": "prepare",
            }
        })
    );
    assert_eq!(body["workspace_root"], temp.path().display().to_string());
    assert_eq!(body["diagnostics"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["diagnostics"][0]["kind"], "requires_hypergraph");
}

#[tokio::test]
async fn observe_refuses_pending_or_interrupted_before_snapshot_access() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    runtime.edit_sessions().mark_pending(temp.path());

    let result = observe(
        ObserveParams {
            workspace: temp.path().display().to_string(),
            request: ObserveRequest::Goto(GotoParams {
                target: NavigationTargetParams {
                    qualified_name: Some("missing::Thing".to_string()),
                    file: None,
                    byte_start: None,
                    byte_end: None,
                    line_start: None,
                    line_end: None,
                    node_id: None,
                },
                budget: None,
                allow_stale_snapshot: Some(true),
                exports_consumer: None,
                exports_kind: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect("pending or interrupted freshness is a refusal RESULT, not a transport error");

    let body = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(result));
    assert_eq!(
        body["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false })
    );
    assert_eq!(
        body["setup_action"],
        serde_json::json!({
            "tool": "workspace",
            "arguments": {
                "workspace": temp.path().display().to_string(),
                "action": "prepare",
            }
        })
    );
    assert_eq!(body["diagnostics"][0]["kind"], "read_freshness_refusal");
    assert_eq!(
        body["diagnostics"][0]["session_freshness"],
        "pending_or_interrupted"
    );
}

/// On-point slice 2 (changed on purpose; it was `strict_stale_observe_returns_the_canonical_stale_envelope`,
/// which pinned the stale refusal of TM-02): a strict observe over a stale snapshot answers from it
/// while the background rebuild runs, as a success result with one structured block that carries
/// the `stale_answer` marker naming the changed file.
#[tokio::test]
async fn strict_stale_observe_answers_from_the_last_snapshot_with_the_stale_marker() {
    let runtime = crate::test_support::test_runtime();
    runtime.set_auto_build_wait_for_test(Some(std::time::Duration::ZERO));
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    // Rewrite source under the published snapshot: the workspace fingerprint moves.
    std::fs::write(
        temp.path().join("src/lib.rs"),
        "pub fn caller() {\n    callee();\n}\n\npub fn callee() -> i32 {\n    2\n}\n",
    )
    .expect("make the snapshot stale");

    let result = observe(
        ObserveParams {
            workspace: temp.path().display().to_string(),
            request: ObserveRequest::Goto(GotoParams {
                target: NavigationTargetParams {
                    qualified_name: Some("fixture::callee".to_string()),
                    file: None,
                    byte_start: None,
                    byte_end: None,
                    line_start: None,
                    line_end: None,
                    node_id: None,
                },
                budget: None,
                allow_stale_snapshot: None,
                exports_consumer: None,
                exports_kind: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect("a stale snapshot is a tool result, not a transport error");

    assert_ne!(
        result.is_error,
        Some(true),
        "stale state is not an error result"
    );
    assert_eq!(
        result.content.len(),
        1,
        "one structured block, no prose body"
    );
    let body: serde_json::Value = serde_json::from_str(&first_text(&result)).expect("stale JSON");
    assert_ne!(
        body["status"], "stale",
        "a stale snapshot is no refusal: {body}"
    );
    assert!(
        body.to_string().contains("fixture::callee"),
        "the answer of the last snapshot: {body}"
    );
    let marker = body["diagnostics"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["kind"] == "stale_answer"))
        .unwrap_or_else(|| panic!("the stale marker: {body}"));
    assert_eq!(marker["changed_files"], serde_json::json!(["src/lib.rs"]));
    assert!(
        marker["workspace_fingerprint"]
            .as_str()
            .is_some_and(|fingerprint| !fingerprint.is_empty()
                && fingerprint != marker["snapshot_fingerprint"]),
        "the marker names both fingerprints: {marker}"
    );
    let workspace = runtime.admit_workspace(temp.path()).expect("admit");
    assert!(
        runtime
            .wait_for_background_build(&workspace, std::time::Duration::from_secs(300))
            .await
    );
}

#[tokio::test]
async fn observe_lenses_execute_over_synthetic_snapshot() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();
    let target = NavigationTargetParams {
        qualified_name: Some("fixture::callee".to_string()),
        file: None,
        byte_start: None,
        byte_end: None,
        line_start: None,
        line_end: None,
        node_id: None,
    };

    let goto = observe(
        ObserveParams {
            workspace: dir.clone(),
            request: ObserveRequest::Goto(GotoParams {
                target: target.clone(),
                budget: None,
                allow_stale_snapshot: None,
                exports_consumer: None,
                exports_kind: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect("goto result");
    let goto_json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(goto));
    assert!(
        goto_json.get("focus").is_none(),
        "default item focus omitted: {goto_json}"
    );
    assert_eq!(goto_json["focal_node"]["qualified_name"], "fixture::callee");

    let body = observe(
        ObserveParams {
            workspace: dir.clone(),
            request: ObserveRequest::ShowBody(ShowBodyParams {
                target: target.clone(),
                budget: None,
                allow_stale_snapshot: None,
                cursor: None,
                line_offset: None,
                line_limit: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect("show_body result");
    let body_json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(body));
    assert_eq!(body_json["focus"]["scale"], "body");
    assert!(
        body_json["body"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("pub fn callee() -> i32")),
        "{body_json}"
    );

    let callers = observe(
        ObserveParams {
            workspace: dir,
            request: ObserveRequest::ShowCallers(ShowCallersParams {
                target,
                depth: Some(1),
                budget: None,
                allow_stale_snapshot: None,
                cursor: None,
                list: None,
                offset: None,
                limit: None,
                caller_target_kinds: None,
                callee_target_kinds: None,
                caller_crate: None,
                include_references: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect("show_callers result");
    let callers_json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(callers));
    assert_eq!(
        callers_json["focal_node"]["qualified_name"],
        "fixture::callee"
    );
    assert_eq!(callers_json["callgraph"]["callers_page"]["total"], 1);
}

#[tokio::test]
async fn observe_zoom_in_matches_graph_view_salience() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    let expected_qualified_name = {
        let snap = open_test_snapshot(&runtime, &dir);
        let nav = Navigator::new(&snap).with_budget(50_000);
        let module_view = nav
            .goto(rmc_graph_view::Location::Module(cleanup.salience_module_id))
            .expect("goto salience module");
        nav.zoom_in(&module_view)
            .expect("graph-view zoom in")
            .focal_node()
            .expect("graph-view focal node")
            .qualified_name()
            .to_string()
    };

    let zoom = observe(
        ObserveParams {
            workspace: dir,
            request: ObserveRequest::Zoom(ZoomParams {
                direction: ZoomDirectionParam::In,
                target: NavigationTargetParams {
                    qualified_name: Some("fixture::salience".to_string()),
                    file: None,
                    byte_start: None,
                    byte_end: None,
                    line_start: None,
                    line_end: None,
                    node_id: None,
                },
                budget: None,
                allow_stale_snapshot: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect("zoom result");
    let zoom_json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(zoom));

    assert!(
        zoom_json.get("focus").is_none(),
        "default item focus omitted: {zoom_json}"
    );
    assert_eq!(
        zoom_json["focal_node"]["qualified_name"].as_str(),
        Some(expected_qualified_name.as_str())
    );
    assert_eq!(expected_qualified_name, "fixture::salience::zzz_distinct");
    assert_eq!(
        zoom_json["pick"]["rule"],
        rmc_graph_view::zoom_rule_id(rmc_graph_view::ZOOM_RULE_MODULE)
    );
    assert_eq!(zoom_json["pick"]["rule"], "most_salient_child");
    assert_eq!(
        zoom_json["pick"]["candidates"][0]["qualified_name"].as_str(),
        Some(expected_qualified_name.as_str())
    );
    let total = zoom_json["pick"]["candidates_page"]["total"]
        .as_u64()
        .expect("total");
    assert!(total >= 2, "{zoom_json}");
    assert_eq!(
        zoom_json["pick"]["candidates"].as_array().map(Vec::len),
        Some(usize::try_from(total).unwrap().min(10))
    );
    // On-point slice 6b (changed on purpose; report section 11, cut 17): the default pick gives
    // one salience number, `uses`; the whole salience record comes with `detail: debug`.
    assert!(
        zoom_json["pick"]["candidates"][0].get("salience").is_none(),
        "{zoom_json}"
    );
}

#[test]
fn navigation_target_requires_one_target_shape() {
    assert!(navigation_target(NavigationTargetParams::default()).is_err());
    assert!(
        navigation_target(NavigationTargetParams {
            qualified_name: Some("a::b".to_string()),
            file: Some("src/lib.rs".to_string()),
            byte_start: None,
            byte_end: None,
            line_start: None,
            line_end: None,
            node_id: None,
        })
        .is_err()
    );
    assert!(
        navigation_target(NavigationTargetParams {
            qualified_name: None,
            file: Some("src/lib.rs".to_string()),
            byte_start: Some(0),
            byte_end: None,
            line_start: None,
            line_end: None,
            node_id: None,
        })
        .is_err()
    );
}

/// A writer that republishes (under the workspace exclusive guard, as `build_hypergraph` does)
/// waits while a reader holds its guard; the reader's evidence keeps the revision it opened, and
/// the next request renders the republished one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_republishing_writer_waits_while_a_reader_holds_its_guard() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let before = paged_body_graph_binding(&runtime, directory.clone()).await;
    let workspace = runtime.admit_workspace(temp.path()).unwrap();

    let reader = runtime
        .workspace_locks()
        .lock_shared_root(&workspace, temp.path())
        .await;
    // Test-only observation on this thread; the production path uses a blocking worker.
    let evidence = ReadinessEvidence::observe(&runtime, &reader, SessionSource::Observe, None)
        .expect("evidence");
    let first_id = evidence.graph_id().expect("CURRENT").to_string();

    let (writer_runtime, writer_workspace, writer_path) = (
        runtime.clone(),
        workspace.clone(),
        temp.path().to_path_buf(),
    );
    let writer = tokio::spawn(async move {
        let _exclusive = writer_runtime
            .workspace_locks()
            .lock_exclusive_root(&writer_workspace, &writer_path)
            .await;
        tokio::task::spawn_blocking(move || {
            let cleanup = persist_synthetic_observe_fixture_with(
                &writer_path,
                |model| {
                    model.bindings.pop();
                },
                false,
            );
            let graph_id = rmc_graph_store::open_current(&cleanup.graph_store)
                .unwrap()
                .expect("republished")
                .graph_id()
                .to_string();
            (cleanup, graph_id)
        })
        .await
        .expect("republish task")
    });
    runtime.workspace_locks().await_contention(1).await;
    assert!(
        !writer.is_finished(),
        "the writer waits for the reader's guard"
    );
    assert_eq!(evidence.graph_id(), Some(first_id.as_str()));
    assert!(
        evidence
            .snapshot()
            .unwrap()
            .lookup_by_qualified_name("fixture::callee")
            .unwrap()
            .is_some()
    );
    drop(evidence);
    drop(reader);

    let (_republished, second_id) = tokio::time::timeout(READ_HANG, writer)
        .await
        .expect("writer finishes")
        .expect("writer joins");
    assert_ne!(second_id, first_id);
    let after = paged_body_graph_binding(&runtime, directory).await;
    assert_ne!(
        after, before,
        "the next request renders the republished revision"
    );
}

/// P10 R6 / Slice 5b: twelve concurrent paged `show_body` reads never contend on Edit RAM and
/// all bind the exact same stateless `(graph_id, snapshot_fingerprint, file_content_hash)` cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_stateless_reads_bind_the_same_graph_snapshot() {
    const READERS: usize = 12;
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture_with(temp.path(), |_| {}, true);
    let directory = temp.path().display().to_string();

    let readers = (0..READERS)
        .map(|_| {
            let (runtime, directory) = (runtime.clone(), directory.clone());
            tokio::spawn(async move {
                observe(
                    paged_show_body(directory, callee_target(), None, None, Some(1)),
                    &runtime,
                )
                .await
            })
        })
        .collect::<Vec<_>>();
    let mut graph_bindings = std::collections::BTreeSet::new();
    for reader in readers {
        let result = tokio::time::timeout(READ_HANG, reader)
            .await
            .expect("reader finishes")
            .expect("reader joins")
            .expect("stateless read succeeds");
        let json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(result));
        let cursor = json["page"]["next_cursor"].as_str().expect("next cursor");
        let payload = decode_body_cursor(cursor).expect("decode cursor");
        assert_eq!(payload.graph_parts.fingerprint.len(), 16);
        graph_bindings.insert(payload.graph_binding);
    }
    assert_eq!(
        graph_bindings.len(),
        1,
        "every reader bound the same published graph snapshot"
    );
}

/// Step 14: `node_id` names the same node as its qualified name, as the full id or a unique
/// 8-digit prefix, in `goto` and in `show_body`. An unknown prefix is a request error.
#[tokio::test]
async fn a_node_id_target_names_the_same_node_as_its_qualified_name() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();
    let callee_hex = synthetic_node_id(5).to_hex();

    for node_id in [callee_hex.clone(), callee_hex[..8].to_string()] {
        let target = NavigationTargetParams {
            node_id: Some(node_id.clone()),
            ..Default::default()
        };
        let goto = observe(
            ObserveParams {
                workspace: dir.clone(),
                request: ObserveRequest::Goto(GotoParams {
                    target: target.clone(),
                    budget: None,
                    allow_stale_snapshot: None,
                    exports_consumer: None,
                    exports_kind: None,
                    view_options: ReadViewOptionsParams::default(),
                }),
            },
            &runtime,
        )
        .await
        .expect("goto by node id");
        let goto_json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(goto));
        assert_eq!(
            goto_json["focal_node"]["qualified_name"], "fixture::callee",
            "{node_id}"
        );

        let body = observe(
            ObserveParams {
                workspace: dir.clone(),
                request: ObserveRequest::ShowBody(ShowBodyParams {
                    target,
                    budget: None,
                    allow_stale_snapshot: None,
                    cursor: None,
                    line_offset: None,
                    line_limit: None,
                    view_options: ReadViewOptionsParams::default(),
                }),
            },
            &runtime,
        )
        .await
        .expect("show_body by node id");
        let body_json = rmc_tools_test_support::on_point_fixture::v2_flat_json(Ok(body));
        assert_eq!(body_json["focus"]["scale"], "body", "{node_id}");
    }

    let error = observe(
        ObserveParams {
            workspace: dir.clone(),
            request: ObserveRequest::Goto(GotoParams {
                target: NavigationTargetParams {
                    node_id: Some("abcdef01".to_string()),
                    ..Default::default()
                },
                budget: None,
                allow_stale_snapshot: None,
                exports_consumer: None,
                exports_kind: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await
    .expect_err("an unknown node id is a request error");
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(
        error.message.contains("no node id starts with `abcdef01`"),
        "{}",
        error.message
    );
}

#[test]
fn a_node_id_target_excludes_the_other_target_shapes() {
    assert!(matches!(
        navigation_target(NavigationTargetParams {
            node_id: Some("0505050505".to_string()),
            ..Default::default()
        }),
        Ok(NavigationTarget::NodeId(id)) if id == "0505050505"
    ));
    for params in [
        NavigationTargetParams {
            node_id: Some("0505050505".to_string()),
            qualified_name: Some("fixture::callee".to_string()),
            ..Default::default()
        },
        NavigationTargetParams {
            node_id: Some("0505050505".to_string()),
            file: Some("src/lib.rs".to_string()),
            ..Default::default()
        },
    ] {
        let error = navigation_target(params).expect_err("two target shapes");
        assert!(
            error.message.contains("mutually exclusive"),
            "{}",
            error.message
        );
    }
}

#[tokio::test]
async fn cold_observe_auto_builds_process_free_refuses_missing_inputs_and_refuses_pending_journal()
{
    use sha2::{Digest, Sha256};

    let temp = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let ws = base.join("ws");
    let artifacts = base.join("artifacts");
    let units = base.join("units.json");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir(&artifacts).unwrap();
    // No Cargo.toml: build can only come from supplied unit inputs.
    let source = "pub fn observed_value() -> u32 { 42 }\n";
    std::fs::write(ws.join("src/lib.rs"), source).unwrap();
    let hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    let inputs = serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "observe-auto-prep-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
        "units": [{
            "id": "obs-lib",
            "package_id": "obs_fixture@1",
            "package_name": "obs_fixture",
            "crate_name": "obs_fixture",
            "target_name": "obs_fixture",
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
    });
    std::fs::write(&units, serde_json::to_vec(&inputs).unwrap()).unwrap();

    let goto_params = || ObserveParams {
        workspace: ws.display().to_string(),
        request: ObserveRequest::Goto(GotoParams {
            target: NavigationTargetParams {
                qualified_name: Some("obs_fixture::observed_value".to_string()),
                file: None,
                byte_start: None,
                byte_end: None,
                line_start: None,
                line_end: None,
                node_id: None,
            },
            budget: None,
            allow_stale_snapshot: None,
            exports_consumer: None,
            exports_kind: None,
            view_options: ReadViewOptionsParams::default(),
        }),
    };

    let _deny = rmc_graph_store::fingerprint::deny_processes_for_test();

    // 1. Missing UnitInputs returns SetupRequired naming rmc-input-capture with 0 subprocesses.
    let unconfigured_art = base.join("art-unconfigured");
    std::fs::create_dir(&unconfigured_art).unwrap();
    let unconfigured = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&unconfigured_art).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let missing_body = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(goto_params(), &unconfigured).await,
    );
    assert_eq!(
        missing_body["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{missing_body}"
    );
    assert_eq!(
        missing_body["setup_action"], "capture_unit_inputs",
        "{missing_body}"
    );
    assert!(
        missing_body["diagnostics"][0]["capture_command"]
            .as_str()
            .is_some_and(|cmd| cmd.contains("rmc-input-capture")),
        "{missing_body}"
    );

    // 2. Pending `.rmc-journal` refuses cold observe cleanly and publishes nothing.
    let journal_art = base.join("art-journal");
    std::fs::create_dir(&journal_art).unwrap();
    let journal_runtime = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&journal_art).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units.clone())),
    )
    .unwrap();
    let admitted = journal_runtime.admit_workspace(&ws).unwrap();
    let journal_dir = journal_art.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        admitted.identity().device(),
        admitted.identity().inode()
    ));
    std::fs::create_dir_all(&journal_dir).unwrap();
    std::fs::write(journal_dir.join("journal"), "rmc-journal v3\n").unwrap();
    let journal_body = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(goto_params(), &journal_runtime).await,
    );
    assert_eq!(
        journal_body["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{journal_body}"
    );
    assert_eq!(journal_body["code"], "recovery_required", "{journal_body}");
    assert!(
        rmc_graph_store::open_current(&journal_runtime.workspace_graph_store(&admitted).unwrap())
            .unwrap()
            .is_none()
    );

    // 3. Valid UnitInputs: cold observe auto-builds process-free and resolves the focus item.
    let runtime = RuntimeState::standalone_with_input_policy(
        rmc_workspace_fs::ArtifactRoot::open(&artifacts).unwrap(),
        rmc_runtime::BuildInputPolicy::UnitInputs(Some(units)),
    )
    .unwrap();
    let ok_body = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(goto_params(), &runtime).await,
    );
    assert_eq!(
        ok_body["status"],
        serde_json::json!({ "answered": true, "complete": true, "exhaustive": true }),
        "{ok_body}"
    );
    assert_eq!(
        ok_body["focal_node"]["qualified_name"],
        "obs_fixture::observed_value"
    );
}

/// End-to-end tests of `goto`, `zoom` and the request admission on the on-point fixture (slice 0c
/// part 2 of `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use crate::observe::test_support::{
        on_point_copies, on_point_observe, on_point_observe_at, on_point_observe_in,
    };
    use serde_json::{Value, json};

    async fn goto(params: Value) -> Value {
        on_point_observe(json!({ "lens": "goto", "params": params })).await
    }

    async fn zoom(params: Value) -> Value {
        on_point_observe(json!({ "lens": "zoom", "params": params })).await
    }

    fn labels(response: &Value) -> Vec<String> {
        response["neighbors"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The `binding_kind` of every export row, and their count.
    fn export_kinds(response: &Value) -> Vec<String> {
        response["exports"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["binding_kind"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn assert_no_extern_crate_exports(response: &Value) {
        let kinds = export_kinds(response);
        assert!(!kinds.is_empty(), "exports are listed: {response:#}");
        assert!(
            !kinds.iter().any(|kind| kind == "extern_crate_import"),
            "no Cargo dependency is a pub(crate) export: {:#}",
            response["exports"]
        );
        if let Some(total) = response["exports_page"]["total"].as_u64() {
            assert_eq!(total as usize, kinds.len(), "the total counts exports only");
        }
    }

    /// On-point output format: a `show_body` answer, written as the router writes it
    /// (`wire_shape::read_envelope`, then `wire_text::render_blocks`), sends the body in a
    /// plain-text block of its own: one `//` header line, then exactly the file's lines.
    #[tokio::test]
    async fn show_body_sends_the_exact_source_lines_in_a_block_of_their_own() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let params: crate::params::ObserveParams = serde_json::from_value(json!({
            "workspace": fixture.directory(),
            "request": {
                "lens": "show_body",
                "params": { "qualified_name": "config::paths::data_dir" },
            }
        }))
        .expect("observe params");
        let result = super::observe(params, fixture.runtime())
            .await
            .expect("show_body result");
        let blocks: Vec<String> = result
            .content
            .iter()
            .map(|block| block.as_text().expect("text block").text.clone())
            .collect();
        assert_eq!(blocks.len(), 2, "{blocks:#?}");
        let json: Value = serde_json::from_str(&blocks[0]).expect("the JSON block");
        let body = &json["data"]["body"];
        assert_eq!(body["text_block"], 1, "{json:#}");
        assert!(body.get("text").is_none(), "{json:#}");
        let file = body["file"].as_str().expect("file");
        let start = body["line_start"].as_u64().expect("line_start") as usize;
        let end = body["line_end"].as_u64().expect("line_end") as usize;
        let (header, text) = blocks[1].split_once('\n').expect("a header line");
        assert_eq!(header, format!("// {file}:{start}-{end}"));
        let source = fixture.read(file);
        let expected: Vec<&str> = source
            .lines()
            .skip(start - 1)
            .take(end + 1 - start)
            .collect();
        assert_eq!(text.lines().collect::<Vec<_>>(), expected, "{}", blocks[1]);
        // The token cost of the answer counts both blocks.
        let bytes: usize = blocks.iter().map(String::len).sum();
        assert_eq!(
            json["data"]["token_cost"].as_u64(),
            Some(bytes.div_ceil(4) as u64),
            "{json:#}"
        );
    }

    #[tokio::test]
    async fn positive_goto_resolves_a_function_with_its_file_and_lines() {
        let response = goto(json!({ "qualified_name": "config::paths::data_dir" })).await;
        assert_eq!(
            response["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true }),
            "{response:#}"
        );
        let focal = &response["focal_node"];
        assert_eq!(
            focal["qualified_name"], "config::paths::data_dir",
            "{response:#}"
        );
        assert_eq!(focal["file"], "crates/config/src/paths.rs", "{response:#}");
        assert_eq!(focal["line_end"], 38, "{response:#}");
    }

    #[tokio::test]
    async fn defect_14_i_1_a_missing_workspace_path_is_workspace_not_found() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let missing = format!("{}/no-such-dir", fixture.directory());
        let response = on_point_observe_at(
            fixture.runtime(),
            &missing,
            json!({ "lens": "goto", "params": { "qualified_name": "config::paths::data_dir" } }),
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
        assert!(
            response["error"]
                .to_string()
                .contains("workspace_not_found"),
            "{response:#}"
        );
        assert!(
            !response.to_string().contains("pending"),
            "no pending-edits text: {response:#}"
        );
    }

    #[tokio::test]
    async fn defect_0a_14_11_a_budget_that_the_smallest_view_fits_returns_it() {
        let refused = goto(json!({ "qualified_name": "agent::turn", "budget": 1 })).await;
        let message = refused["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        // "view too large: <N> tokens > budget 1": N is the smallest view.
        let smallest: usize = message
            .split("view too large: ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|tokens| tokens.parse().ok())
            .unwrap_or_else(|| panic!("the refusal names the smallest view: {refused:#}"));
        let response = goto(json!({ "qualified_name": "agent::turn", "budget": smallest })).await;
        assert!(
            response["error"].is_null(),
            "budget {smallest}: {response:#}"
        );
    }

    #[tokio::test]
    async fn defect_14_i_3_an_ambiguous_name_lists_its_candidates() {
        // store/src/error.rs:5 and transport/src/lib.rs:38 both declare StoreError.
        let response = goto(json!({ "qualified_name": "StoreError" })).await;
        let error = response["error"].to_string();
        for candidate in ["store::error::StoreError", "transport::StoreError"] {
            assert!(error.contains(candidate), "{candidate}: {response:#}");
        }
    }

    /// On-point slice 1 (proposal 7.4.11, defect `11 I-7`): `body_line_limit` on a zoom in to a
    /// function attaches its body, cut at that limit.
    #[tokio::test]
    async fn defect_11_i_7_zoom_in_with_body_line_limit_attaches_the_body() {
        let response = zoom(json!({
            "qualified_name": "config::paths::data_dir",
            "direction": "in",
            "body_line_limit": 3,
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        let returned = response["body"]["lines_page"]["returned"]
            .as_u64()
            .unwrap_or(0);
        assert!((1..=3).contains(&returned), "{response:#}");
        assert!(
            response["body"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("data_dir")),
            "{response:#}"
        );
        // Without the option, the zoom moves the focus and attaches no text, as before.
        let plain =
            zoom(json!({ "qualified_name": "config::paths::data_dir", "direction": "in" })).await;
        assert!(plain.get("body").is_none(), "{plain:#}");
    }

    /// On-point slice 1 (proposal 7.6.3, the notice half of `10 I-3`): the map pane names the
    /// target kinds that it lists (default `lib`, `bin`; no spurious `unknown`), and counts the
    /// role-admitted edge crates that they hid.
    #[tokio::test]
    async fn defect_10_i_3_the_map_pane_says_its_kinds_and_what_they_hid() {
        let pane = |kinds: Option<Value>, all_roles: bool| async move {
            let mut params = json!({ "qualified_name": "agent", "include_map_pane": true });
            if all_roles {
                params["include_tests"] = json!(true);
                params["include_examples"] = json!(true);
            }
            if let Some(kinds) = kinds {
                params["include_target_kinds"] = kinds;
            }
            goto(params).await["map_pane"]["scope"].clone()
        };
        let default = pane(None, false).await;
        assert_eq!(
            default["target_kinds"],
            json!(["lib", "bin"]),
            "{default:#}"
        );
        let all_roles_default = pane(None, true).await;
        let every = pane(
            Some(json!([
                "lib", "bin", "example", "test", "bench", "build", "unknown"
            ])),
            true,
        )
        .await;
        assert!(
            every.get("crates_hidden_by_target_kind").is_none(),
            "{every:#}"
        );
        let count = |scope: &Value| scope["crates"].as_array().map_or(0, Vec::len) as u64;
        let hidden = all_roles_default["crates_hidden_by_target_kind"]
            .as_u64()
            .unwrap_or(0);
        assert_eq!(hidden, 2, "{all_roles_default:#}");
        assert_eq!(
            count(&all_roles_default) + hidden,
            count(&every),
            "{all_roles_default:#} {every:#}"
        );
    }

    #[tokio::test]
    async fn defect_09_i_1_a_file_focus_lists_each_item_once() {
        let response =
            goto(json!({ "file": "crates/config/src/paths.rs", "neighbor_limit": 50 })).await;
        let rows = labels(&response);
        let mut unique = rows.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(rows.len(), unique.len(), "each item once: {rows:#?}");
    }

    #[tokio::test]
    async fn defect_10_i_3_the_map_pane_keeps_every_lib_crate_of_the_edges() {
        // Each lib crate has a `cfg(test)` copy; until slice 3a the pane kept one copy per name,
        // by node-id order, and dropped the crate when that copy was the test one. Three copies
        // of the fixture order the copies independently.
        for fixture in on_point_copies() {
            let response = on_point_observe_in(
                fixture,
                json!({ "lens": "goto", "params": { "qualified_name": "agent", "include_map_pane": true } }),
            )
            .await;
            let crates: Vec<String> = response["map_pane"]["scope"]["crates"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            for name in ["coord_tools", "store", "transport"] {
                assert!(crates.iter().any(|row| row == name), "{name} in {crates:?}");
            }
        }
    }

    /// Slice 4b: the focal module is its own file, whole, and keeps its `mod` line as
    /// `declared_at`; it keeps its file's inner attributes and `//!` docs (`09 I-8`).
    #[tokio::test]
    async fn defect_09_i_9_a_module_focus_names_the_module_file() {
        let response = goto(json!({ "qualified_name": "agent::turn" })).await;
        let focus = format!("{}{}", response["focal_node"], response["focus"]);
        assert!(focus.contains("crates/agent/src/turn/mod.rs"), "{focus}");
        let focal = &response["focal_node"];
        assert_eq!(focal["file"], "crates/agent/src/turn/mod.rs", "{focal:#}");
        assert_eq!(focal["line_start"], 1, "{focal:#}");
        assert_eq!(
            focal["declared_at"]["file"], "crates/agent/src/lib.rs",
            "{focal:#}"
        );
        assert!(focal["declared_at"]["line_start"].is_u64(), "{focal:#}");
        assert!(
            focal["attributes"]
                .to_string()
                .contains("module_name_repetitions"),
            "{focal:#}"
        );
    }

    #[tokio::test]
    async fn defect_11_i_1_zoom_in_picks_the_largest_child_module() {
        // streaming.rs has 85 lines, stream_retry.rs 5; stream_retry has the longer `mod` line.
        let response = zoom(json!({ "qualified_name": "agent::turn", "direction": "in" })).await;
        assert_eq!(
            response["focal_node"]["qualified_name"], "agent::turn::streaming",
            "{response:#}"
        );
    }

    /// Changed on purpose in slice 4b: the zoom starts at `agent::turn`, whose children are
    /// modules only. From the root `agent` the rule picks its function `default_runtime` (a
    /// function ranks above a submodule), so no module was ever the focal node there.
    #[tokio::test]
    async fn defect_11_i_6_a_focal_module_names_its_own_file() {
        let response = zoom(json!({ "qualified_name": "agent::turn", "direction": "in" })).await;
        let focal = &response["focal_node"];
        assert_eq!(focal["node_kind"], "module", "{focal:#}");
        let name = focal["qualified_name"].as_str().unwrap_or_default();
        let path = name
            .strip_prefix("agent::")
            .unwrap_or(name)
            .replace("::", "/");
        let text = focal.to_string();
        assert!(
            text.contains(&format!("crates/agent/src/{path}/mod.rs"))
                || text.contains(&format!("crates/agent/src/{path}.rs")),
            "the focal module {name} names its own file: {focal:#}"
        );
        assert!(
            focal["file"]
                .as_str()
                .is_some_and(|file| file.ends_with(&format!("{path}.rs"))),
            "{focal:#}"
        );
    }

    /// Slice 5b: the extern prelude of a crate root (each Cargo dependency, modelled as a
    /// `pub(crate)` `extern crate` binding) is no export, and no import neighbour.
    #[tokio::test]
    async fn defect_09_i_7_a_crate_root_has_no_extern_crate_export() {
        let response = goto(json!({ "qualified_name": "store" })).await;
        assert_no_extern_crate_exports(&response);
        let every = goto(json!({ "qualified_name": "agent", "neighbor_limit": 100 })).await;
        let imports: Vec<String> = every["neighbors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["relation"] == "import")
            .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
            .collect();
        // The root of agent imports only from its own modules (`pub use builder::…`); its
        // manifest dependencies are reached through the extern prelude alone.
        for dependency in [
            "tokio",
            "serde",
            "thiserror",
            "store",
            "transport",
            "coord_tools",
        ] {
            assert!(
                !imports.iter().any(|label| label == dependency),
                "{dependency} is no import neighbour: {imports:?}"
            );
        }
    }

    #[tokio::test]
    async fn defect_10_i_7_export_options_have_no_extern_crate_row() {
        for kind in ["all", "reexports"] {
            let response = goto(json!({ "qualified_name": "agent", "exports_kind": kind })).await;
            assert_no_extern_crate_exports(&response);
        }
    }

    /// Slice 5b: the items of a file are in source order, so the pick is the first item, and the
    /// pick's rule says so.
    #[tokio::test]
    async fn defect_11_i_2_zoom_into_a_file_picks_its_first_item() {
        let response =
            zoom(json!({ "file": "crates/config/src/paths.rs", "direction": "in" })).await;
        assert_eq!(
            response["focal_node"]["qualified_name"], "config::paths::STORE_DIR_ENV",
            "{response:#}"
        );
        // On-point slice 6c (changed on purpose, the lean envelope): the rule by its id.
        assert_eq!(
            response["pick"]["rule"], "first_item_in_source_order",
            "{response:#}"
        );
        // The candidates follow the lines of paths.rs: the const (7), the enum (11) and its
        // variants, the struct (22), `fmt` of its Display impl (25), `data_dir` (31).
        let names: Vec<String> = response["pick"]["candidates"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
            .collect();
        let at = |name: &str| names.iter().position(|row| row == name);
        assert_eq!(at("config::paths::DataDir"), Some(1), "{names:#?}");
        assert!(
            at("config::paths::DataDirError") < at("config::paths::data_dir")
                && at("config::paths::DataDirError").is_some(),
            "{names:#?}"
        );
    }

    /// Slice 5b: a member of a trait impl has no parent node; zoom out reaches its self type.
    #[tokio::test]
    async fn defect_11_i_11_zoom_out_of_a_trait_impl_method_reaches_its_parent() {
        let response = zoom(json!({
            "qualified_name": "config::paths::<DataDirError as std::fmt::Display>::fmt",
            "direction": "out",
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        let focal = response["focal_node"]["qualified_name"]
            .as_str()
            .unwrap_or_default();
        assert!(focal.starts_with("config::paths"), "{response:#}");
        assert_eq!(focal, "config::paths::DataDirError", "{response:#}");
        // goto on the member lists the same parent.
        let member = goto(json!({
            "qualified_name": "config::paths::<DataDirError as std::fmt::Display>::fmt",
            "neighbor_limit": 50,
        }))
        .await;
        let parents: Vec<&Value> = member["neighbors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["relation"] == "parent")
            .collect();
        assert_eq!(parents.len(), 1, "{member:#}");
        assert_eq!(
            parents[0]["qualified_name"], "config::paths::DataDirError",
            "{member:#}"
        );
        // Its view reads the declarations of the module of the impl: no "unavailable" claim.
        let unavailable = member["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["kind"] == "coverage_incomplete")
            .flat_map(|row| row["capabilities"].as_array().cloned().unwrap_or_default())
            .any(|claim| claim["capability"] == "declarations" && claim["state"] == "unavailable");
        assert!(!unavailable, "{member:#}");

        // Track 6 (`11 I-11`): `goto` on the target type lists its proven trait-impl member
        // with `relation: "trait_impl_member"`.
        let owner = goto(json!({
            "qualified_name": "config::paths::DataDirError",
            "neighbor_limit": 50,
        }))
        .await;
        let trait_members: Vec<&Value> = owner["neighbors"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["relation"] == "trait_impl_member")
            .collect();
        assert!(
            trait_members.iter().any(|row| row["qualified_name"]
                == "config::paths::<DataDirError as std::fmt::Display>::fmt"),
            "goto(DataDirError) must list Display::fmt with relation trait_impl_member: {owner:#}"
        );
    }

    #[tokio::test]
    async fn defect_11_i_12_zoom_out_counts_exports_without_extern_crates() {
        for (from, to) in [("store::record", "store"), ("agent::builder", "agent")] {
            let response = zoom(json!({ "qualified_name": from, "direction": "out" })).await;
            assert_eq!(response["focal_node"]["qualified_name"], to, "{response:#}");
            assert_no_extern_crate_exports(&response);
        }
    }

    /// Slice 5b (decided): `include_target_kinds` lists the edge crates of those kinds, and always
    /// the focus's own crate; the schema says so.
    #[tokio::test]
    async fn positive_include_target_kinds_keeps_the_focus_crate_and_says_so() {
        let response = goto(json!({
            "qualified_name": "agent",
            "include_map_pane": true,
            "include_target_kinds": ["bin"],
        }))
        .await;
        let crates: Vec<String> = response["map_pane"]["scope"]["crates"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
            .collect();
        assert!(crates.iter().any(|name| name == "agent"), "{response:#}");
        for lib in ["store", "config", "transport"] {
            assert!(!crates.iter().any(|name| name == lib), "{lib}: {crates:?}");
        }
        let schema =
            serde_json::to_value(schemars::schema_for!(crate::params::ReadViewOptionsParams))
                .expect("schema");
        let text = schema["properties"]["include_target_kinds"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("always the focus's own crate"), "{text}");
    }

    /// Slice 5b (Frontend `node_source_keys`): the source coverage of an out-of-line module is
    /// the coverage of its own file, not of the file of its `mod` line.
    #[tokio::test]
    async fn defect_10_i_11_a_module_focus_reads_the_coverage_of_its_own_file() {
        // On-point slice 6b (changed on purpose; report section 12): the claims of the whole file
        // are internal accounting, sent with `debug: true`.
        let response = goto(json!({
            "qualified_name": "agent::turn",
            "include_coverage": true,
            "debug": true,
        }))
        .await;
        let source = response["focal_node"]["semantic_facts"]["source_coverage"].to_string();
        assert!(source.contains("crates/agent/src/turn/mod.rs"), "{source}");
        assert!(!source.contains("crates/agent/src/lib.rs"), "{source}");
    }

    /// Slice 5b: a file span that no item covers names the module of the file.
    #[tokio::test]
    async fn defect_09_i_14_a_span_with_no_item_names_its_module() {
        // paths.rs:1 is its `//!` line, outside every item.
        let response = goto(json!({
            "file": "crates/config/src/paths.rs",
            "byte_start": 0,
            "byte_end": 10,
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        let note = response["diagnostics"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == "no_item_at_span"))
            .unwrap_or_else(|| panic!("a note: {response:#}"));
        assert_eq!(
            note["module"]["qualified_name"], "config::paths",
            "{note:#}"
        );
    }

    /// On-point slice 6b (proposal 12, richer answers: neighbours by kind): an enum lists its
    /// variants and a trait its methods before the siblings, and a trait lists its impls
    /// (`implementor`).
    #[tokio::test]
    async fn defect_09_i_3_goto_lists_neighbours_by_kind() {
        let response = goto(json!({ "qualified_name": "store::record::RecordKind" })).await;
        let rows = labels(&response);
        for variant in ["User", "Assistant", "ToolCall", "ToolResult", "Turn"] {
            let name = format!("store::record::RecordKind::{variant}");
            assert!(rows.contains(&name), "the variant {name}: {rows:#?}");
        }
        let response = goto(json!({ "qualified_name": "coord_tools::tool::Tool" })).await;
        let rows = labels(&response);
        assert!(
            rows.iter()
                .any(|row| row == "coord_tools::tool::Tool::execute"),
            "a trait lists its methods: {rows:#?}"
        );
        let implementors = response["neighbors"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|row| row["relation"] == "implementor")
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        assert!(
            !implementors.is_empty(),
            "a trait lists its impls: {response:#}"
        );
        assert!(
            implementors.len() >= 2,
            "both impls of Tool: {implementors:#?}"
        );
        for implementor in implementors {
            assert!(
                implementor["qualified_name"]
                    .as_str()
                    .is_some_and(|label| label.contains(" as ")),
                "{implementor:#}"
            );
            assert!(implementor["loc"]["file"].is_string(), "{implementor:#}");
        }
        // A struct lists its fields, at their lines.
        let response = goto(json!({ "qualified_name": "store::record::TranscriptRecord" })).await;
        let rows = labels(&response);
        for field in ["session_id", "seq", "kind"] {
            let name = format!("store::record::TranscriptRecord::{field}");
            assert!(rows.contains(&name), "the field {name}: {rows:#?}");
        }
    }

    #[tokio::test]
    async fn defect_09_i_4_a_method_signature_keeps_receiver_and_generics() {
        let response = goto(json!({ "qualified_name": "coord_tools::tool::Tool::execute" })).await;
        let signature = response["focal_node"]["signature"]
            .as_str()
            .unwrap_or_default();
        // fn execute<'a>(&'a self, args: ToolArguments, cancel: &'a CancelToken) -> ToolFuture<'a>
        for part in ["execute<'a>", "&'a self", "args: ToolArguments"] {
            assert!(signature.contains(part), "{part}: {signature}");
        }
    }

    /// The `stale_answer` marker of a response, if it has one.
    fn stale_answer(response: &Value) -> Option<&Value> {
        response["diagnostics"]
            .as_array()?
            .iter()
            .find(|diagnostic| diagnostic["kind"] == "stale_answer")
    }

    /// On-point slice 2, exit criteria 1 and 2 of section 8, and `09 I-13` (the trace of
    /// `allow_stale_snapshot`): after a one-file edit, `observe` answers from the last snapshot
    /// with the marker that names the file, with and without `allow_stale_snapshot`; after the
    /// rebuild it answers fresh, with no marker.
    #[tokio::test]
    async fn positive_after_a_one_file_edit_observe_answers_with_the_stale_marker() {
        use rmc_tools_test_support::on_point_fixture::{OnPoint, off_runtime};
        let fixture = off_runtime(|| OnPoint::build("observe-edit"));
        let edited = "crates/config/src/tools.rs";
        fixture.write(
            edited,
            &format!("{}\n// An edit after the build.\n", fixture.read(edited)),
        );
        fixture
            .runtime()
            .set_auto_build_wait_for_test(Some(std::time::Duration::ZERO));
        for allow_stale in [false, true] {
            let response = on_point_observe_in(
                &fixture,
                json!({
                    "lens": "goto",
                    "params": {
                        "qualified_name": "config::paths::data_dir",
                        "allow_stale_snapshot": allow_stale,
                    }
                }),
            )
            .await;
            assert!(response["error"].is_null(), "{response:#}");
            assert_ne!(response["status"], "requires_setup", "{response:#}");
            let marker = stale_answer(&response)
                .unwrap_or_else(|| panic!("a stale answer carries the marker: {response:#}"));
            assert_eq!(marker["changed_files"], json!([edited]), "{marker:#}");
            assert_eq!(marker["rebuild"]["state"], "running", "{marker:#}");
        }
        assert!(
            fixture
                .runtime()
                .wait_for_background_build(
                    &fixture.workspace(),
                    std::time::Duration::from_secs(300)
                )
                .await
        );
        let fresh = on_point_observe_in(
            &fixture,
            json!({ "lens": "goto", "params": { "qualified_name": "config::paths::data_dir" } }),
        )
        .await;
        assert!(fresh["error"].is_null(), "{fresh:#}");
        assert!(stale_answer(&fresh).is_none(), "{fresh:#}");
    }

    #[tokio::test]
    async fn observe_caps_reduced_coverage_diagnostic_arrays_at_twenty() {
        let (_temp, ws_path, runtime) =
            rmc_tools_test_support::static_reduced_coverage_fixture("observe-reduced-cov", |sc| {
                sc["uncached_registry_derives"] =
                    json!((0..25).map(|i| format!("crate_{i:02}")).collect::<Vec<_>>());
                sc["unproven_external_aliases"] =
                    json!((0..22).map(|i| format!("alias_{i:02}")).collect::<Vec<_>>());
            })
            .await;
        let params: crate::params::ObserveParams = serde_json::from_value(json!({
            "workspace": ws_path.display().to_string(),
            "request": { "lens": "goto", "params": { "qualified_name": "demo::alpha" } },
        }))
        .unwrap();
        let body = rmc_tools_test_support::on_point_fixture::v2_flat_json(
            crate::observe::observe(params, &runtime).await,
        );
        let diag = body["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["kind"] == "reduced_coverage")
            .unwrap_or_else(|| panic!("expected reduced_coverage diagnostic: {body:#}"));
        assert_eq!(
            diag["uncached_registry_derives"].as_array().unwrap().len(),
            20
        );
        assert_eq!(diag["uncached_registry_derives_total"], 25);
        assert_eq!(
            diag["unproven_external_aliases"].as_array().unwrap().len(),
            20
        );
        assert_eq!(diag["unproven_external_aliases_total"], 22);
        let msg = diag["message"].as_str().unwrap();
        assert!(msg.contains("+5 more") && msg.contains("+2 more"), "{msg}");
    }

    #[tokio::test]
    async fn issue_12_map_pane_aligns_metrics_with_workspace_overview() {
        let pin = |resp: &Value, name: &str| {
            resp["map_pane"]["scope"]["crates"]
                .as_array()
                .expect("crates")
                .iter()
                .find(|c| c["qualified_name"] == name)
                .unwrap_or_else(|| panic!("missing crate {name}: {resp:#}"))
                .clone()
        };
        let prod = goto(json!({
            "qualified_name": "config::paths::data_dir",
            "detail": "inspect"
        }))
        .await;
        assert_eq!(
            prod["map_pane"]["scope"]["target_kinds"],
            json!(["lib", "bin"]),
            "{prod:#}"
        );
        assert_eq!(pin(&prod, "config")["afferent"], 3, "{prod:#}");
        assert_eq!(pin(&prod, "agent")["afferent"], 1, "{prod:#}");
        assert_eq!(pin(&prod, "store")["afferent"], 1, "{prod:#}");

        let with_tests = goto(json!({
            "qualified_name": "config::paths::data_dir",
            "detail": "inspect",
            "include_tests": true
        }))
        .await;
        assert_eq!(pin(&with_tests, "config")["afferent"], 4, "{with_tests:#}");
        assert_eq!(pin(&with_tests, "agent")["afferent"], 2, "{with_tests:#}");
        assert_ne!(
            prod["map_pane"]["key"], with_tests["map_pane"]["key"],
            "role filter change must invalidate map_pane reuse key"
        );
    }

    #[tokio::test]
    async fn gap_03_goto_gates_sibling_neighbors_and_keeps_neighbors_page_exact() {
        let target = "store::record::TranscriptRecord";
        fn rels(resp: &Value) -> Vec<&str> {
            resp["neighbors"]
                .as_array()
                .expect("neighbors")
                .iter()
                .filter_map(|row| row["relation"].as_str())
                .collect()
        }

        let default_resp = goto(json!({ "qualified_name": target })).await;
        let default_rels = rels(&default_resp);
        for required in ["parent", "field", "trait_impl_member", "reexport"] {
            assert!(
                default_rels.contains(&required),
                "{required}: {default_rels:?}"
            );
        }
        assert!(!default_rels.contains(&"sibling"), "{default_resp:#}");
        assert!(
            default_resp.get("neighbors_page").is_none(),
            "{default_resp:#}"
        );

        let overview = goto(json!({ "qualified_name": target, "detail": "overview" })).await;
        assert!(!rels(&overview).contains(&"sibling"), "{overview:#}");

        let with_siblings =
            goto(json!({ "qualified_name": target, "include_siblings": true })).await;
        assert!(
            rels(&with_siblings)
                .iter()
                .filter(|&&r| r == "sibling")
                .count()
                >= 3,
            "{with_siblings:#}"
        );
        assert!(default_resp["token_cost"].as_u64() < with_siblings["token_cost"].as_u64());

        let cut = goto(json!({ "qualified_name": target, "neighbor_limit": 2 })).await;
        let cut_rels = rels(&cut);
        assert!(!cut_rels.contains(&"sibling"), "{cut:#}");
        assert_eq!(cut["neighbors_page"]["returned"], cut_rels.len(), "{cut:#}");
        assert_eq!(
            cut["neighbors_page"]["total"],
            default_rels.len(),
            "{cut:#}"
        );
        assert_eq!(cut["neighbors_page"]["has_more"], true, "{cut:#}");
        let expected_hint = format!("neighbor_limit={}", default_rels.len());
        assert!(
            cut["neighbors_page"]["hint"]
                .as_str()
                .is_some_and(|h| h.contains(&expected_hint)),
            "{cut:#}"
        );

        for detail in ["inspect", "debug"] {
            let preset = goto(json!({ "qualified_name": target, "detail": detail })).await;
            assert!(rels(&preset).contains(&"sibling"), "{detail}: {preset:#}");
            let overridden = goto(json!({
                "qualified_name": target,
                "detail": detail,
                "include_siblings": false
            }))
            .await;
            assert!(
                !rels(&overridden).contains(&"sibling"),
                "{detail}: {overridden:#}"
            );
        }
    }

    #[tokio::test]
    async fn issue_40_zoom_lightweight_start_preserves_scales_step0_coverage_and_errors() {
        // 1. Root module -> Crate (`zoom out`), then Crate -> root module (`zoom in`, by node_id)
        //    and Crate -> Workspace (`zoom out`, by node_id).
        let root_mod_out = zoom(json!({
            "qualified_name": "config",
            "direction": "out",
            "ids": "full",
        }))
        .await;
        assert_eq!(root_mod_out["focus"]["scale"], "crate", "{root_mod_out:#}");
        let crate_id = root_mod_out["focal_node"]["id"]
            .as_str()
            .expect("crate node id")
            .to_owned();

        let crate_in = zoom(json!({
            "node_id": crate_id,
            "direction": "in",
        }))
        .await;
        assert_eq!(crate_in["focus"]["scale"], "module", "{crate_in:#}");
        assert_eq!(
            crate_in["pick"]["rule"], "crate_root_module",
            "{crate_in:#}"
        );

        let crate_out = zoom(json!({
            "node_id": crate_id,
            "direction": "out",
        }))
        .await;
        assert_eq!(crate_out["focus"]["scale"], "workspace", "{crate_out:#}");

        // 2. Module -> salient child (`zoom in`), Module -> Crate (`zoom out`).
        let mod_in = zoom(json!({
            "qualified_name": "config::paths",
            "direction": "in",
        }))
        .await;
        assert_eq!(mod_in["pick"]["rule"], "most_salient_child", "{mod_in:#}");

        let mod_out = zoom(json!({
            "qualified_name": "config::paths",
            "direction": "out",
        }))
        .await;
        assert_eq!(
            mod_out["focal_node"]["qualified_name"], "config",
            "{mod_out:#}"
        );

        // 3. Item -> Body (`zoom in`, with and without `body_line_limit`) and Item -> Module (`zoom out`).
        let item_in = zoom(json!({
            "qualified_name": "config::paths::data_dir",
            "direction": "in",
            "body_line_limit": 5,
        }))
        .await;
        assert_eq!(item_in["focus"]["scale"], "body", "{item_in:#}");
        assert!(item_in["body"]["text"].is_string(), "{item_in:#}");

        let item_out = zoom(json!({
            "qualified_name": "config::paths::data_dir",
            "direction": "out",
        }))
        .await;
        assert_eq!(
            item_out["focal_node"]["qualified_name"], "config::paths",
            "{item_out:#}"
        );

        // 4. Unresolved name keeps candidate suggestions and exact error shape; file zoom out
        //    returns `invalid_scale_move` without materializing start context.
        let unresolved = on_point_observe(json!({
            "lens": "zoom",
            "params": { "qualified_name": "data_dir", "direction": "in" },
        }))
        .await;
        assert_eq!(
            unresolved["error"]["data"]["kind"], "unresolved_name",
            "{unresolved:#}"
        );
        assert!(
            unresolved["error"]["data"]["candidates"]
                .as_array()
                .is_some_and(|c| c.iter().any(|v| v == "config::paths::data_dir")),
            "{unresolved:#}"
        );

        let file_out_err = on_point_observe(json!({
            "lens": "zoom",
            "params": { "file": "crates/config/src/paths.rs", "direction": "out" },
        }))
        .await;
        assert_eq!(
            file_out_err["error"]["data"]["kind"], "invalid_scale_move",
            "{file_out_err:#}"
        );
        assert_eq!(
            file_out_err["error"]["data"]["field"], "request.params.direction",
            "{file_out_err:#}"
        );

        // 5. Step-0 coverage parity: zooming from an incomplete module (`app::dropped`) or
        //    incomplete file (`src/dropped.rs`) preserves exact `step: 0` `coverage_incomplete`
        //    diagnostics even though the start ContextView is never materialized.
        use rmc_graph_model::{
            AnchorKind, CoverageKey, CoverageState, ExtractionModel, GraphDraft, ItemKind, Node,
            NodeId, NodeKind, ResolutionGap, ResolutionGapKind, ResolutionScope, RustEdition,
            SemanticCapability, SemanticFacts, SourceAnchor, SourceFileFact, workspace_hash,
        };
        use std::collections::{BTreeMap, BTreeSet};

        let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../target/test-data/observe-zoom-step0");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("issue40-")
            .tempdir_in(&base)
            .unwrap();
        let ws_dir = dir.path().join("workspace");
        let art_dir = dir.path().join("artifacts");
        std::fs::create_dir_all(ws_dir.join("src")).unwrap();
        std::fs::create_dir_all(&art_dir).unwrap();
        let lib_src = "pub mod dropped;\n";
        let dropped_src = "pub fn kept() {}\npub fn second() {}\n";
        std::fs::write(ws_dir.join("src/lib.rs"), lib_src).unwrap();
        std::fs::write(ws_dir.join("src/dropped.rs"), dropped_src).unwrap();
        let hash = workspace_hash(&ws_dir);

        let ws = NodeId::from_components(&["z40", "ws"]);
        let krate = NodeId::from_components(&["z40", "app"]);
        let root_mod = NodeId::from_components(&["z40", "app_mod"]);
        let dropped_mod = NodeId::from_components(&["z40", "dropped"]);
        let kept = NodeId::from_components(&["z40", "kept"]);
        let second = NodeId::from_components(&["z40", "second"]);
        let mk_node =
            |id, kind, name: &str, parent, file: Option<&str>, span, mod_file: Option<&str>| Node {
                id,
                kind,
                display_name: name.rsplit("::").next().unwrap().into(),
                qualified_name: name.into(),
                crate_id: (kind != NodeKind::Workspace).then_some(krate),
                parent_id: parent,
                item_kind: (kind == NodeKind::Item).then_some(ItemKind::Function),
                file: file.map(str::to_owned),
                span,
                module_source_file: mod_file.map(str::to_owned),
                module_child_dir: (kind == NodeKind::Module).then(|| "src".into()),
                visibility: Some("pub".into()),
                attributes: Vec::new(),
                crate_target_kind: (kind == NodeKind::Crate).then(|| "lib".into()),
            };
        let nodes = [
            mk_node(ws, NodeKind::Workspace, "workspace", None, None, None, None),
            mk_node(krate, NodeKind::Crate, "app", Some(ws), None, None, None),
            mk_node(
                root_mod,
                NodeKind::Module,
                "app",
                Some(krate),
                Some("src/lib.rs"),
                Some((0, lib_src.len() as u32)),
                Some("src/lib.rs"),
            ),
            mk_node(
                dropped_mod,
                NodeKind::Module,
                "app::dropped",
                Some(root_mod),
                Some("src/lib.rs"),
                Some((0, lib_src.len() as u32)),
                Some("src/dropped.rs"),
            ),
            mk_node(
                kept,
                NodeKind::Item,
                "app::dropped::kept",
                Some(dropped_mod),
                Some("src/dropped.rs"),
                Some((0, 16)),
                None,
            ),
            mk_node(
                second,
                NodeKind::Item,
                "app::dropped::second",
                Some(dropped_mod),
                Some("src/dropped.rs"),
                Some((17, 35)),
                None,
            ),
        ];
        let lib_file = SourceFileFact::new(
            &hash,
            "src/lib.rs".into(),
            lib_src,
            BTreeMap::from([(krate, RustEdition::Rust2021)]),
        )
        .unwrap();
        let dropped_file = SourceFileFact::new(
            &hash,
            "src/dropped.rs".into(),
            dropped_src,
            BTreeMap::from([(krate, RustEdition::Rust2021)]),
        )
        .unwrap();
        let model = ExtractionModel {
            workspace_root: ws_dir.clone(),
            workspace_hash: hash,
            workspace_id: ws,
            nodes: nodes.into_iter().map(|n| (n.id, n)).collect(),
            bindings: Vec::new(),
            usages: Vec::new(),
            contains: vec![
                (ws, krate),
                (krate, root_mod),
                (root_mod, dropped_mod),
                (dropped_mod, kept),
                (dropped_mod, second),
            ],
            signatures: Vec::new(),
            statics: Vec::new(),
            trait_implementation_sets: Vec::new(),
            semantic_facts: SemanticFacts::default(),
        };
        let mut draft = GraphDraft::from_extraction_model(model.clone()).unwrap();
        draft
            .add_source_file(lib_file.clone(), lib_src.into())
            .unwrap();
        draft
            .add_source_file(dropped_file.clone(), dropped_src.into())
            .unwrap();
        for node in model.nodes.values() {
            if let (Some(path), Some((start, end))) = (node.file.as_deref(), node.span) {
                let fid = if path == "src/lib.rs" {
                    lib_file.id
                } else {
                    dropped_file.id
                };
                let anchor = SourceAnchor::new(
                    fid,
                    start,
                    end,
                    if node.kind == NodeKind::Module {
                        AnchorKind::Module
                    } else {
                        AnchorKind::Declaration
                    },
                );
                draft.add_source_anchor(anchor.clone()).unwrap();
                draft.attach_node_anchor(node.id, anchor.id).unwrap();
            }
            for cap in [
                SemanticCapability::References,
                SemanticCapability::Calls,
                SemanticCapability::Bindings,
            ] {
                draft
                    .set_coverage(
                        CoverageKey::new(ResolutionScope::SemanticNode(node.id), cap),
                        CoverageState::Complete,
                    )
                    .unwrap();
            }
        }
        // Complete declarations on `src/lib.rs`; incomplete declarations (1 gap) on `src/dropped.rs`.
        draft
            .set_coverage(
                CoverageKey::new(
                    ResolutionScope::SourceFile {
                        file: lib_file.id,
                        compilation: krate,
                    },
                    SemanticCapability::Declarations,
                ),
                CoverageState::Complete,
            )
            .unwrap();
        let dropped_scope = ResolutionScope::SourceFile {
            file: dropped_file.id,
            compilation: krate,
        };
        let gap = draft
            .record_gap(ResolutionGap::new(
                dropped_scope.clone(),
                Some(dropped_file.id),
                Some((0, 16)),
                SemanticCapability::Declarations,
                ResolutionGapKind::GeneratedMacro,
                Vec::new(),
            ))
            .unwrap();
        draft
            .set_coverage(
                CoverageKey::new(dropped_scope, SemanticCapability::Declarations),
                CoverageState::Incomplete {
                    gaps: BTreeSet::from([gap]),
                },
            )
            .unwrap();
        let sealed = draft.seal().unwrap();
        let store = rmc_graph_store::test_graph_store(&art_dir, &ws_dir).unwrap();
        rmc_graph_store::persist_sealed_graph(
            &store,
            "z40-fixture",
            &sealed,
            "caller-provided-semantic-model-v1",
            "none: synthetic model",
            "caller-provided-semantic-model-v1",
        )
        .unwrap();

        let runtime = rmc_runtime::RuntimeState::standalone_legacy_cargo(
            rmc_workspace_fs::ArtifactRoot::open(&art_dir).unwrap(),
        )
        .unwrap();
        let workspace = ws_dir.display().to_string();
        let raw = super::observe(
            super::ObserveParams {
                workspace: workspace.clone(),
                request: super::ObserveRequest::Zoom(super::ZoomParams {
                    direction: super::ZoomDirectionParam::Out,
                    target: super::NavigationTargetParams {
                        qualified_name: Some("app::dropped".to_string()),
                        file: None,
                        byte_start: None,
                        byte_end: None,
                        line_start: None,
                        line_end: None,
                        node_id: None,
                    },
                    budget: None,
                    allow_stale_snapshot: Some(true),
                    view_options: super::ReadViewOptionsParams::default(),
                }),
            },
            &runtime,
        )
        .await;
        let body = rmc_tools_test_support::on_point_fixture::v2_flat_json(raw);
        assert_eq!(body["status"]["complete"], false, "{body:#}");
        let cov_diag = body["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .find(|d| d["kind"] == "coverage_incomplete")
            .unwrap_or_else(|| panic!("expected coverage_incomplete diagnostic: {body:#}"));
        assert_eq!(cov_diag["lens"], "zoom", "{cov_diag:#}");
        let caps = cov_diag["capabilities"].as_array().expect("capabilities");
        assert!(
            caps.iter().any(|c| {
                c["capability"] == "declarations"
                    && c["scope"] == "module app::dropped"
                    && c["state"] == "incomplete"
                    && c["step"] == 0
            }),
            "step-0 claim for discarded start module must be preserved: {cov_diag:#}"
        );

        // Also check Step-0 coverage when zooming IN from a gap-affected `Location::File`.
        let file_raw = super::observe(
            super::ObserveParams {
                workspace,
                request: super::ObserveRequest::Zoom(super::ZoomParams {
                    direction: super::ZoomDirectionParam::In,
                    target: super::NavigationTargetParams {
                        qualified_name: None,
                        file: Some("src/dropped.rs".to_string()),
                        byte_start: None,
                        byte_end: None,
                        line_start: None,
                        line_end: None,
                        node_id: None,
                    },
                    budget: None,
                    allow_stale_snapshot: Some(true),
                    view_options: super::ReadViewOptionsParams::default(),
                }),
            },
            &runtime,
        )
        .await;
        let file_body = rmc_tools_test_support::on_point_fixture::v2_flat_json(file_raw);
        assert_eq!(file_body["status"]["complete"], false, "{file_body:#}");
        assert_eq!(
            file_body["focal_node"]["qualified_name"], "app::dropped::kept",
            "{file_body:#}"
        );
        assert_eq!(
            file_body["pick"]["rule"], "first_item_in_source_order",
            "{file_body:#}"
        );
        let file_cov_diag = file_body["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .find(|d| d["kind"] == "coverage_incomplete")
            .unwrap_or_else(|| panic!("expected coverage_incomplete diagnostic: {file_body:#}"));
        let file_caps = file_cov_diag["capabilities"]
            .as_array()
            .expect("capabilities");
        assert!(
            file_caps.iter().any(|c| {
                c["capability"] == "declarations"
                    && c["scope"] == "file src/dropped.rs"
                    && c["state"] == "incomplete"
                    && c["step"] == 0
            }),
            "step-0 claim for discarded start file must be preserved: {file_cov_diag:#}"
        );
    }
}

#[test]
fn reduced_coverage_diagnostic_lists_missing_outside_manifests_capped_at_twenty() {
    let coverage = rmc_runtime::ReducedCoverage {
        missing_outside_manifests: (0..21)
            .map(|i| (format!("/s/sib{i:02}/Cargo.toml"), format!("sib{i:02}")))
            .collect(),
        ..Default::default()
    };
    let diag = reduced_coverage_diagnostic(&coverage, String::new());
    let manifests = diag["missing_outside_manifests"].as_array().unwrap();
    assert_eq!(manifests.len(), 20);
    let first = serde_json::json!({ "name": "sib00", "manifest": "/s/sib00/Cargo.toml" });
    assert_eq!(manifests[0], first);
    assert_eq!(diag["missing_outside_manifests_total"], 21);
}
