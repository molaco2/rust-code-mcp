use super::*;

/// The one `stale_answer` diagnostic of an envelope.
fn stale_markers(envelope: &serde_json::Value) -> Vec<serde_json::Value> {
    envelope["diagnostics"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|row| row["kind"] == "stale_answer")
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// On-point slice 2 (changed on purpose; it was `strict_stale_observe_returns_the_same_stale_envelope_family_as_discover`,
/// TM-02's stale refusal): strict observe and discover over a stale snapshot both answer from it,
/// as success results, with the SAME `stale_answer` marker. With no configured inputs no rebuild
/// can start, and the marker says so. Changed on purpose in on-point slice 4b: its `setup_action`
/// is the capture step (it was the prepare step, which fails until the capture), and its `capture`
/// names the command, its `--workspace` and `--output` paths, and the new source file.
#[tokio::test]
async fn strict_stale_observe_and_discover_answer_with_the_same_stale_marker() {
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path();
    let _cleanup = persist_synthetic_router_snapshot(root);
    make_router_snapshot_stale(root);
    std::fs::write(root.join("src/extra.rs"), "pub fn extra() {}\n").expect("a new source file");
    let router = test_unconfigured_router();
    let directory = root.display().to_string();

    let observed = canonical_envelope(
        "observe",
        router
            .observe_typed(rmc_tools_params_request::ObserveParams {
                workspace: directory.clone(),
                request: rmc_tools_params_request::ObserveRequest::Goto(
                    rmc_tools_params_request::GotoParams {
                        target: qualified_target("validation_fixture::alpha"),
                        budget: None,
                        allow_stale_snapshot: None,
                        exports_consumer: None,
                        exports_kind: None,
                        view_options: Default::default(),
                    },
                ),
            })
            .await
            .expect("strict stale observe is a tool result, not a transport error"),
    )
    .expect("observe envelope");
    let discovered = canonical_envelope(
        "discover",
        router
            .discover_typed(rmc_tools_params_request::DiscoverParams {
                workspace: directory.clone(),
                request: rmc_tools_params_request::DiscoverRequest::Lookup(
                    rmc_tools_params_request::LookupParams {
                        name: "validation_fixture::alpha".to_string(),
                        fuzzy: false,
                        scope: None,
                        kind: None,
                        min_score: None,
                        include_tests: None,
                        include_examples: None,
                    },
                ),
                allow_stale_snapshot: None,
                include_coverage: None,
                pagination: Default::default(),
            })
            .await
            .expect("strict stale discover result"),
    )
    .expect("discover envelope");

    assert_ne!(
        observed.is_error,
        Some(true),
        "stale is not an error result"
    );
    assert_eq!(
        observed.content.len(),
        1,
        "one structured block, no prose body"
    );
    let observe_envelope = envelope_json(&observed);
    let discover_envelope = envelope_json(&discovered);
    // Envelope v2 (on-point slice 6a): a stale answer is answered (v1: its status was not `stale`).
    assert!(status_facts(&observe_envelope).0, "{observe_envelope}");
    assert!(status_facts(&discover_envelope).0, "{discover_envelope}");
    let observe_markers = stale_markers(&observe_envelope);
    let discover_markers = stale_markers(&discover_envelope);
    assert_eq!(observe_markers.len(), 1, "{observe_envelope}");
    assert_eq!(discover_markers.len(), 1, "{discover_envelope}");
    let (observe_marker, discover_marker) = (&observe_markers[0], &discover_markers[0]);
    for marker in [observe_marker, discover_marker] {
        assert_eq!(marker["changed_files"], serde_json::json!(["src/lib.rs"]));
        assert_eq!(marker["rebuild"]["state"], "blocked", "{marker}");
        assert_eq!(
            marker["rebuild"]["blocked_by"], "capture_unit_inputs",
            "no rebuild can start without inputs: {marker}"
        );
        assert!(marker.get("rebuild_blocked").is_none(), "{marker}");
        assert_eq!(marker["setup_action"], "capture_unit_inputs", "{marker}");
        let capture = &marker["capture"];
        assert!(
            capture["command"].as_str().is_some_and(|command| {
                command.starts_with("rmc-input-capture --workspace ")
                    && command.contains(" --output ")
            }),
            "{marker}"
        );
        assert!(
            capture["workspace"].is_string() && capture["output"].is_string(),
            "{marker}"
        );
        assert_eq!(
            capture["new_files"],
            serde_json::json!(["src/extra.rs"]),
            "{marker}"
        );
        let marker_text = serde_json::to_string(marker).unwrap();
        assert_eq!(
            marker_text.matches("rmc-input-capture").count(),
            1,
            "{marker_text}"
        );
        assert_eq!(
            marker_text.matches("src/lib.rs").count(),
            1,
            "{marker_text}"
        );
        assert_eq!(
            marker_text.matches("src/extra.rs").count(),
            1,
            "{marker_text}"
        );
    }
    assert_eq!(
        observe_marker, discover_marker,
        "both surfaces carry the same marker"
    );
}

/// TM-04, on-point slice 2 (changed on purpose; it was `..._and_stays_under_one_kilobyte`, which
/// measured the compact stale refusal): a stale answer says its cause ONCE. The marker lives in the
/// single top-level diagnostics list (never mirrored under `data`), and its message is not repeated
/// as prose.
#[tokio::test]
async fn stale_discover_reports_one_cause_once() {
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path();
    let _cleanup = persist_synthetic_router_snapshot(root);
    make_router_snapshot_stale(root);
    let router = test_unconfigured_router();
    let directory = root.display().to_string();

    let stale = |request| async {
        canonical_envelope(
            "discover",
            router
                .discover_typed(rmc_tools_params_request::DiscoverParams {
                    workspace: directory.clone(),
                    request,
                    allow_stale_snapshot: None,
                    include_coverage: None,
                    pagination: Default::default(),
                })
                .await
                .expect("stale discover is a tool result"),
        )
        .expect("discover envelope")
    };

    let lookup = stale(rmc_tools_params_request::DiscoverRequest::Lookup(
        rmc_tools_params_request::LookupParams {
            name: "validation_fixture::alpha".to_string(),
            fuzzy: false,
            scope: None,
            kind: None,
            min_score: None,
            include_tests: None,
            include_examples: None,
        },
    ))
    .await;
    let overview = stale(
        rmc_tools_params_request::DiscoverRequest::WorkspaceOverview(
            serde_json::from_value(serde_json::json!({})).expect("overview params"),
        ),
    )
    .await;

    for (mode, result) in [("lookup", &lookup), ("workspace_overview", &overview)] {
        let body = first_text(result);
        assert_eq!(
            body.matches("\"stale_answer\"").count(),
            1,
            "{mode}: the stale cause appears exactly once: {body}"
        );
        assert_eq!(
            body.matches("answered from the last published snapshot")
                .count(),
            1,
            "{mode}: the stale message is never repeated as prose: {body}"
        );
        let envelope = envelope_json(result);
        assert!(
            status_facts(&envelope).0,
            "{mode}: a stale answer is no refusal: {envelope}"
        );
        assert_eq!(stale_markers(&envelope).len(), 1, "{mode}: {envelope}");
        assert!(
            envelope["data"].get("diagnostics").is_none(),
            "{mode}: diagnostics are moved out of data, not copied: {envelope}"
        );
    }
}

/// Slice 5b: `observe` cursors bind strictly to `(graph_id, snapshot_fingerprint, file_content_hash)`
/// with zero Edit RAM coupling, so a paged `observe.show_body` cursor survives `simulate` cleanly.
#[allow(clippy::await_holding_lock)]
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn observe_cursors_survive_simulate_edit_with_zero_edit_coupling() {
    let _serial = ROUTER_E2E_SERIAL.lock().expect("serialize router e2e");
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path();
    materialize_router_fixture(root);
    let _cleanup = clear_router_test_snapshots(root);
    let router = test_router();
    build_router_snapshot(&router, root).await;
    let directory = root.display().to_string();

    let first_page = router
        .observe_typed(rmc_tools_params_request::ObserveParams {
            workspace: directory.clone(),
            request: rmc_tools_params_request::ObserveRequest::ShowBody(
                rmc_tools_params_request::ShowBodyParams {
                    target: qualified_target("validation_fixture::alpha"),
                    budget: None,
                    allow_stale_snapshot: None,
                    cursor: None,
                    line_offset: Some(0),
                    line_limit: Some(1),
                    view_options: Default::default(),
                },
            ),
        })
        .await
        .expect("initial show_body page");
    let first_env = envelope_json(&first_page);
    assert_eq!(first_env["page"]["has_more"], true, "{first_env:#}");
    let cursor = first_env["page"]["next_cursor"]
        .as_str()
        .expect("body cursor")
        .to_string();

    // Run `simulate` between pages: must not invalidate `observe` cursors or leave idle state.
    let simulated = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::edit(
                directory.clone(),
                modify_body_op("validation_fixture::alpha", "{\n    1000\n}"),
            ),
        ))
        .await
        .expect("simulate succeeds");
    let simulated_json = result_json(&simulated);
    assert_eq!(simulated_json["gate"]["verdict"], "pass");
    assert!(simulated_json["token"].get("session_epoch").is_none());
    assert!(simulated_json["token"].get("session_rev").is_none());

    let second_page = router
        .observe_typed(rmc_tools_params_request::ObserveParams {
            workspace: directory,
            request: rmc_tools_params_request::ObserveRequest::ShowBody(
                rmc_tools_params_request::ShowBodyParams {
                    target: Default::default(),
                    budget: None,
                    allow_stale_snapshot: None,
                    cursor: Some(cursor),
                    line_offset: None,
                    line_limit: None,
                    view_options: Default::default(),
                },
            ),
        })
        .await
        .expect("observe cursor must survive simulate");
    let second_env = envelope_json(&second_page);
    assert_eq!(second_env["page"]["offset"], 1, "{second_env:#}");
    assert_eq!(second_env["page"]["returned"], 1, "{second_env:#}");
}

/// Slice 6b post-review regression (Finding 1): an implicit `observe` auto-rebuild must clear only
/// the pending-publication flag, never tracked external-edit baselines. After an out-of-band edit
/// to a simulated file, `observe` succeeds by rebuilding CURRENT while `workspace(status)` STILL
/// reports `externally_dirty: true` and the next `simulate` on that file STILL refuses with
/// `ExternalDrift` until explicit `workspace(prepare)` / `workspace(reset)` acknowledges it.
#[allow(clippy::await_holding_lock)]
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn observe_auto_rebuild_preserves_external_drift_and_subsequent_simulate_still_refuses() {
    let _serial = ROUTER_E2E_SERIAL.lock().expect("serialize router e2e");
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path();
    materialize_router_fixture(root);
    let _cleanup = clear_router_test_snapshots(root);
    let router = test_router();
    build_router_snapshot(&router, root).await;
    let directory = root.display().to_string();

    // 1. Simulate an edit on src/lib.rs to seed the tracked file baseline.
    let initial_sim = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::edit(
                directory.clone(),
                modify_body_op("validation_fixture::alpha", "{\n    1000\n}"),
            ),
        ))
        .await
        .expect("initial simulate succeeds");
    assert_eq!(result_json(&initial_sim)["gate"]["verdict"], "pass");

    // 2. Edit src/lib.rs outside MCP.
    let lib_rs = root.join("src/lib.rs");
    let mut updated = std::fs::read_to_string(&lib_rs).expect("read src/lib.rs");
    updated.push_str("\npub fn external_drift_marker() -> i32 { 9 }\n");
    std::fs::write(&lib_rs, updated).expect("external edit to src/lib.rs");

    let status_params = || -> rmc_tools_params_request::WorkspaceParams {
        serde_json::from_value(serde_json::json!({
            "action": "status",
            "workspace": directory.clone(),
        }))
        .expect("workspace status params")
    };

    let status_before = router
        .workspace(Parameters(status_params()))
        .await
        .expect("workspace status before observe");
    assert_eq!(
        result_json(&status_before)["workspace_freshness"]["externally_dirty"],
        true,
        "external edit must be visible before observe"
    );

    // 3. Ordinary `observe` auto-rebuilds the stale graph snapshot.
    let observed = router
        .observe_typed(rmc_tools_params_request::ObserveParams {
            workspace: directory.clone(),
            request: rmc_tools_params_request::ObserveRequest::Goto(
                rmc_tools_params_request::GotoParams {
                    target: qualified_target("validation_fixture::alpha"),
                    budget: None,
                    allow_stale_snapshot: None,
                    exports_consumer: None,
                    exports_kind: None,
                    view_options: Default::default(),
                },
            ),
        })
        .await
        .expect("observe auto-rebuilds and succeeds");
    assert_eq!(
        envelope_json(&observed)["status"],
        serde_json::json!({"answered": true, "complete": true, "exhaustive": true})
    );

    // 4. `workspace(status)` must STILL report `externally_dirty: true`.
    let status_after = router
        .workspace(Parameters(status_params()))
        .await
        .expect("workspace status after observe");
    let status_after_json = result_json(&status_after);
    assert_eq!(
        status_after_json["workspace_freshness"]["externally_dirty"], true,
        "implicit observe auto-rebuild must not erase tracked external-edit baselines: {status_after_json}"
    );

    // 5. Follow-up `simulate` touching src/lib.rs must STILL refuse without minting a token.
    let drifted_sim = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::edit(
                directory.clone(),
                modify_body_op("validation_fixture::alpha", "{\n    2000\n}"),
            ),
        ))
        .await
        .expect("external drift refusal is a structured tool result");
    let drifted_json = result_json(&drifted_sim);
    assert_eq!(
        drifted_json["outcome"], "refused",
        "simulate after observe must refuse external drift: {drifted_json}"
    );
    assert!(
        drifted_json.get("token").is_none(),
        "refused simulate must not mint a token: {drifted_json}"
    );

    // 6. Explicit `workspace(action="prepare")` acknowledges external drift and unblocks simulate.
    let prepare_params: rmc_tools_params_request::WorkspaceParams =
        serde_json::from_value(serde_json::json!({
            "action": "prepare",
            "workspace": directory.clone(),
        }))
        .expect("workspace prepare params");
    router
        .workspace(Parameters(prepare_params))
        .await
        .expect("explicit workspace prepare succeeds");
    let status_cleared = router
        .workspace(Parameters(status_params()))
        .await
        .expect("workspace status after explicit prepare");
    assert_eq!(
        result_json(&status_cleared)["workspace_freshness"]["externally_dirty"],
        false,
        "explicit workspace(prepare) must acknowledge external drift"
    );
    let sim_after_prepare = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::edit(
                directory,
                modify_body_op("validation_fixture::alpha", "{\n    2000\n}"),
            ),
        ))
        .await
        .expect("simulate after explicit prepare succeeds");
    assert_eq!(result_json(&sim_after_prepare)["gate"]["verdict"], "pass");
}

#[tokio::test]
async fn discover_endpoint_refuses_pending_or_interrupted_edits() {
    let router = test_router();
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().display().to_string();
    let params = || rmc_tools_params_request::DiscoverParams {
        workspace: dir.clone(),
        request: rmc_tools_params_request::DiscoverRequest::Lookup(
            rmc_tools_params_request::LookupParams {
                name: "missing::Thing".to_string(),
                fuzzy: false,
                scope: None,
                kind: None,
                min_score: None,
                include_tests: None,
                include_examples: None,
            },
        ),
        allow_stale_snapshot: None,
        include_coverage: None,
        pagination: Default::default(),
    };
    let session_freshness_present = |result: &CallToolResult| {
        result.content.iter().any(|c| {
            c.as_text()
                .is_some_and(|t| t.text.contains("session_freshness"))
        })
    };

    let fresh = router
        .discover_typed(params())
        .await
        .expect("discover returns structured setup diagnostics without a snapshot");
    assert!(
        !session_freshness_present(&fresh),
        "a fresh workspace must not carry read-freshness diagnostics"
    );

    router.runtime.edit_sessions().mark_pending(temp.path());

    let pending = router
        .discover_typed(params())
        .await
        .expect("discover returns structured freshness refusal while pending");
    assert_eq!(
        pending.content.len(),
        1,
        "PendingOrInterrupted is represented in the primary DiscoverResponse, not as a caveat block"
    );
    let body = pending
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.clone())
        .expect("discover body");
    let pending_json: serde_json::Value = serde_json::from_str(&body).expect("discover JSON body");
    assert_eq!(pending_json["v"], 2, "{body}");
    assert_eq!(
        pending_json["status"],
        serde_json::json!({"answered": false, "complete": false, "exhaustive": false}),
        "{body}"
    );
    assert_eq!(
        pending_json["diagnostics"][0]["kind"], "read_freshness_refusal",
        "{body}"
    );
    assert_eq!(
        pending_json["diagnostics"][0]["session_freshness"], "pending_or_interrupted",
        "{body}"
    );
    assert_eq!(
        pending_json["diagnostics"][0]["fix"],
        serde_json::json!({
            "tool": "workspace",
            "arguments": {
                "workspace": temp.path().display().to_string(),
                "action": "prepare",
            }
        }),
        "{body}"
    );
}

/// kNN fixes 6.1–6.3 end-to-end over a stale snapshot through the v2 canonical envelope:
/// - 6.1: degraded hybrid lists `rmc-input-capture` and each new/changed file once;
/// - 6.2: BM25 `text` and degraded `hybrid` rows have v2 shape (`qualified_name`, `item_kind`,
///   `signature`, no raw `preview` or `details.symbol_kind`), and a matched fallback row from the
///   stale snapshot resolves cleanly in `observe goto`;
/// - 6.3: BM25 `text` and degraded `hybrid` hide `tests/` files by default with a `role_filter`
///   diagnostic and return them when `include_tests: true`.
#[tokio::test]
async fn knn_6_1_to_6_3_stale_bm25_emits_v2_rows_applies_role_filter_and_resolves_in_observe() {
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path();
    let _cleanup = persist_synthetic_router_snapshot(root);
    // Keep `src/lib.rs` unchanged (so `validation_fixture::alpha` matches the stale snapshot node)
    // and make the workspace stale by adding a new production file and a new integration test file.
    std::fs::create_dir_all(root.join("tests")).expect("tests dir");
    std::fs::write(
        root.join("src/extra.rs"),
        "/// Extra helper for alpha.\npub fn alpha_extra_prod() -> u32 {\n    2\n}\n",
    )
    .expect("write extra.rs");
    std::fs::write(
        root.join("tests/alpha_it.rs"),
        "#[test]\nfn alpha_test_helper() {\n    assert_eq!(1, 1);\n}\n",
    )
    .expect("write tests/alpha_it.rs");

    let router = test_unconfigured_router();
    let directory = root.display().to_string();

    let call_by_content = |kind: rmc_tools_params_request::ByContentKind,
                           include_tests: Option<bool>| {
        let router = router.clone();
        let directory = directory.clone();
        async move {
            let result = router
                .discover_typed(rmc_tools_params_request::DiscoverParams {
                    workspace: directory,
                    request: rmc_tools_params_request::DiscoverRequest::ByContent(
                        rmc_tools_params_request::ByContentParams {
                            query: "alpha".to_string(),
                            kind,
                            scope: None,
                            embedding_profile: Some("local-cpu-small".to_string()),
                            include_tests,
                            include_examples: None,
                            filters: Default::default(),
                        },
                    ),
                    allow_stale_snapshot: None,
                    include_coverage: None,
                    pagination: Default::default(),
                })
                .await
                .expect("discover by_content result");
            canonical_envelope("discover", result).expect("v2 envelope")
        }
    };

    for (label, kind) in [
        ("text", rmc_tools_params_request::ByContentKind::Text),
        ("hybrid", rmc_tools_params_request::ByContentKind::Hybrid),
    ] {
        let default_res = call_by_content(kind, None).await;
        let default_text = first_text(&default_res);
        let default_env = envelope_json(&default_res);
        let rows = default_env["data"]["candidates"]
            .as_array()
            .unwrap_or_else(|| panic!("{label}: candidates array: {default_env}"));
        assert!(
            !rows.is_empty(),
            "{label}: expected candidates: {default_env}"
        );

        // 6.2: every row has v2 `qualified_name` + `item_kind`, no raw `preview` or `details.symbol_kind`.
        for row in rows {
            assert!(
                row["qualified_name"].is_string(),
                "{label}: row missing qualified_name: {row}"
            );
            assert!(
                row["item_kind"].is_string() || row["node_kind"].is_string(),
                "{label}: row missing item_kind/node_kind: {row}"
            );
            assert!(
                row.get("preview").is_none(),
                "{label}: BM25 row must not emit raw preview: {row}"
            );
            assert!(
                row["details"].get("symbol_kind").is_none(),
                "{label}: BM25 row must not leak details.symbol_kind: {row}"
            );
            assert!(
                row["signature"].is_string(),
                "{label}: BM25 row must emit one-line signature: {row}"
            );
        }

        // Unchanged file matched stale snapshot node cleanly (`validation_fixture::alpha`).
        let matched = rows
            .iter()
            .find(|row| row["qualified_name"] == "validation_fixture::alpha")
            .unwrap_or_else(|| panic!("{label}: expected matched stale node alpha: {default_env}"));
        assert_eq!(matched["item_kind"], "function", "{matched}");
        assert!(
            matched["details"].get("resolved").is_none(),
            "matched stale-snapshot row is resolved: {matched}"
        );

        // New file synthesized to v2 with `resolved: false`.
        let synth = rows
            .iter()
            .find(|row| {
                row["qualified_name"]
                    .as_str()
                    .is_some_and(|n| n.ends_with("alpha_extra_prod"))
            })
            .unwrap_or_else(|| {
                panic!("{label}: expected synthesized row for extra.rs: {default_env}")
            });
        assert_eq!(synth["item_kind"], "function", "{synth}");
        assert_eq!(synth["details"]["resolved"], false, "{synth}");
        assert_eq!(synth["doc"], "Extra helper for alpha.", "{synth}");

        // 6.3: `tests/alpha_it.rs` is hidden by default and counted in `role_filter`.
        assert!(
            !rows.iter().any(|row| row["file"] == "tests/alpha_it.rs"),
            "{label}: tests/ file must be hidden by default: {default_env}"
        );
        let role_diag = default_env["diagnostics"]
            .as_array()
            .and_then(|diags| diags.iter().find(|d| d["kind"] == "role_filter"))
            .unwrap_or_else(|| panic!("{label}: expected role_filter diagnostic: {default_env}"));
        assert_eq!(role_diag["by_role"]["test"], 1, "{label}: {role_diag}");
        assert!(
            role_diag["message"]
                .as_str()
                .is_some_and(|m| m.contains("include_tests=true")),
            "{label}: {role_diag}"
        );

        // `include_tests: true` returns the hidden test row again.
        let with_tests_res = call_by_content(kind, Some(true)).await;
        let with_tests_env = envelope_json(&with_tests_res);
        let with_tests_rows = with_tests_env["data"]["candidates"].as_array().unwrap();
        assert!(
            with_tests_rows
                .iter()
                .any(|row| row["file"] == "tests/alpha_it.rs"),
            "{label}: include_tests=true must return tests/alpha_it.rs: {with_tests_env}"
        );

        // 6.1: on degraded hybrid, `rmc-input-capture` appears once and `readiness` is omitted.
        if matches!(kind, rmc_tools_params_request::ByContentKind::Hybrid) {
            assert_eq!(
                default_text.matches("rmc-input-capture").count(),
                1,
                "hybrid stale response must emit rmc-input-capture once:\n{default_text}"
            );
            assert!(
                default_env["data"].get("readiness").is_none(),
                "non-empty degraded hybrid omits readiness: {default_env}"
            );
        }

        // 6.2 exit criterion: pass the matched fallback row's `qualified_name` to `observe goto`.
        let qname = matched["qualified_name"].as_str().unwrap().to_string();
        let observed = canonical_envelope(
            "observe",
            router
                .observe_typed(rmc_tools_params_request::ObserveParams {
                    workspace: directory.clone(),
                    request: rmc_tools_params_request::ObserveRequest::Goto(
                        rmc_tools_params_request::GotoParams {
                            target: qualified_target(&qname),
                            budget: None,
                            allow_stale_snapshot: None,
                            exports_consumer: None,
                            exports_kind: None,
                            view_options: Default::default(),
                        },
                    ),
                })
                .await
                .expect("observe goto on fallback row"),
        )
        .expect("observe envelope");
        let obs_env = envelope_json(&observed);
        assert!(
            status_facts(&obs_env).0,
            "{label}: observe goto must resolve fallback row {qname}: {obs_env}"
        );
        assert_eq!(
            obs_env["data"]["focal_node"]["qualified_name"], qname,
            "{obs_env}"
        );
    }
}

/// Hardening Pass 2 (Findings #1 & #2, Reviewer Must-Have #1):
/// - Editing `Cargo.toml` (`edition = "2021"` -> `"2024"`, zero `.rs` edits) makes
///   `workspace(status)`, `discover(include_readiness: true)`, `observe`, and `workspace(prepare)`
///   ALL agree the snapshot is stale / blocked naming `Cargo.toml` (zero `stale_answer: blocked`
///   alongside `hypergraph: ready` contradictions!).
/// - Publishing a recaptured `2024` input file + v2 sidecar and calling ordinary `discover`
///   (WITHOUT `workspace(action="prepare")`) detects `Recaptured`, automatically rebuilds the
///   `2024` snapshot, and serves fresh `2024` results.
#[tokio::test]
async fn plan_change_and_recapture_keep_status_discover_observe_prepare_consistent() {
    use rmc_graph_build::UnitInputSet;
    use rmc_graph_build::unit_walk::{
        HostConfigScope, collect_plan_sidecar, publish_unit_input_pair,
    };
    use rmcp::handler::server::wrapper::Parameters;
    use sha2::{Digest, Sha256};
    use std::collections::BTreeMap;

    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/router-freshness-hardening");
    std::fs::create_dir_all(&base).unwrap();
    let temp = tempfile::Builder::new()
        .prefix("unified-freshness-")
        .tempdir_in(&base)
        .unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let ws = root.join("ws");
    let artifacts = root.join("artifacts");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"hardening_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_src = "pub fn alpha() -> u32 { 1 }\n";
    std::fs::write(ws.join("src/lib.rs"), lib_src).unwrap();
    let hash: [u8; 32] = Sha256::digest(lib_src.as_bytes()).into();

    let runtime =
        rmc_runtime::RuntimeState::standalone(rmc_runtime::ArtifactRoot::open(&artifacts).unwrap())
            .unwrap();
    let admitted = runtime.admit_workspace(&ws).unwrap();
    let units_path = runtime
        .build_input_policy()
        .expected_path(&admitted, runtime.artifact_root().admitted_label())
        .expect("default UnitInputs path");

    let write_capture = |edition: &str| {
        let raw = serde_json::json!({
            "schema": 1,
            "producer": {
                "producer": "pass2-router-fixture-v1",
                "compiler": "supplied-compiler-v1",
                "bridge": "supplied-bridge-v1"
            },
            "host_triple": "x86_64-unknown-linux-gnu",
            "target_triple": "x86_64-unknown-linux-gnu",
            "source_roots": [{"id": "workspace", "path": ws, "ownership": "workspace"}],
            "units": [{
                "id": "hardening-demo-lib",
                "package_id": "hardening_demo@0.1.0",
                "package_name": "hardening_demo",
                "crate_name": "hardening_demo",
                "target_name": "hardening_demo",
                "target_kind": "lib",
                "source_root": "workspace",
                "root": "src/lib.rs",
                "edition": edition,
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
        let mut set: UnitInputSet = serde_json::from_value(raw).unwrap();
        set.declared_digest = Some(set.digest().unwrap());
        let sidecar = collect_plan_sidecar(
            &admitted,
            &set,
            BTreeMap::from([("hardening-demo-lib".to_string(), true)]),
            BTreeMap::from([("hardening-demo-lib".to_string(), Default::default())]),
            &HostConfigScope::default(),
        )
        .unwrap();
        publish_unit_input_pair(
            &units_path,
            &serde_json::to_vec(&set).unwrap(),
            &sidecar.to_json_bytes().unwrap(),
            false,
        )
        .unwrap();
    };

    write_capture("2021");
    let router = SearchToolRouter::with_runtime_state(runtime.clone());
    let directory = ws.display().to_string();

    let call_workspace = |payload: serde_json::Value| {
        let router = &router;
        async move {
            let params: rmc_tools_params_request::WorkspaceParams =
                serde_json::from_value(payload).expect("workspace params");
            result_json(
                &router
                    .workspace(Parameters(params))
                    .await
                    .expect("workspace call"),
            )
        }
    };
    let call_discover_overview = || {
        let router = &router;
        let directory = directory.clone();
        async move {
            let raw = router
                .discover_typed(rmc_tools_params_request::DiscoverParams {
                    workspace: directory,
                    request: rmc_tools_params_request::DiscoverRequest::WorkspaceOverview(
                        rmc_tools_params_request::WorkspaceOverviewParams {
                            include_readiness: Some(true),
                            ..Default::default()
                        },
                    ),
                    allow_stale_snapshot: None,
                    include_coverage: None,
                    pagination: Default::default(),
                })
                .await
                .expect("discover overview");
            envelope_json(&canonical_envelope("discover", raw).expect("discover v2"))
        }
    };

    // 1. Initial `prepare` -> fresh across status & discover.
    let prepared = call_workspace(serde_json::json!({
        "action": "prepare",
        "workspace": directory,
        "target": "hypergraph",
        "embed_items": false,
    }))
    .await;
    assert!(prepared.get("graph_id").is_some(), "{prepared}");

    let status_fresh = call_workspace(serde_json::json!({
        "action": "status",
        "workspace": directory,
    }))
    .await;
    assert_eq!(
        status_fresh["health"]["snapshot_state"], "fresh",
        "{status_fresh}"
    );
    assert_eq!(
        status_fresh["workspace_freshness"]["read_freshness"], "fresh",
        "{status_fresh}"
    );

    // 2. Edit Cargo.toml edition 2021 -> 2024 (zero `.rs` edits!).
    std::fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"hardening_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();

    // 2a. `workspace(status)` agrees stale.
    let status_stale = call_workspace(serde_json::json!({
        "action": "status",
        "workspace": directory,
    }))
    .await;
    assert_eq!(
        status_stale["health"]["snapshot_state"], "stale",
        "{status_stale}"
    );
    assert_eq!(
        status_stale["workspace_freshness"]["read_freshness"], "stale",
        "{status_stale}"
    );

    // 2b. `discover(include_readiness: true)` agrees stale + blocked naming Cargo.toml (NO
    // `hypergraph: ready` contradiction!).
    let disc_stale = call_discover_overview().await;
    assert_eq!(
        disc_stale["data"]["readiness"]["hypergraph"]["state"], "stale",
        "discover readiness must agree snapshot is stale: {disc_stale}"
    );
    let stale_diags = stale_markers(&disc_stale);
    assert_eq!(stale_diags.len(), 1, "{disc_stale}");
    assert_eq!(
        stale_diags[0]["rebuild"]["state"], "blocked",
        "{disc_stale}"
    );
    assert!(
        stale_diags[0]["capture"]["plan_trigger"]
            .as_str()
            .is_some_and(|trigger| trigger.starts_with("static plan refused:")),
        "{disc_stale}"
    );

    // 2c. `observe` agrees stale + blocked naming Cargo.toml.
    let obs_raw = router
        .observe_typed(rmc_tools_params_request::ObserveParams {
            workspace: directory.clone(),
            request: rmc_tools_params_request::ObserveRequest::Goto(
                rmc_tools_params_request::GotoParams {
                    target: qualified_target("hardening_demo::alpha"),
                    budget: None,
                    allow_stale_snapshot: None,
                    exports_consumer: None,
                    exports_kind: None,
                    view_options: Default::default(),
                },
            ),
        })
        .await
        .expect("observe stale");
    let obs_stale = envelope_json(&canonical_envelope("observe", obs_raw).expect("observe v2"));
    let obs_diags = stale_markers(&obs_stale);
    assert_eq!(obs_diags.len(), 1, "{obs_stale}");
    assert!(
        obs_diags[0]["capture"]["plan_trigger"]
            .as_str()
            .is_some_and(|trigger| trigger.starts_with("static plan refused:")),
        "{obs_stale}"
    );

    // 2d. `workspace(prepare)` returns `requires_setup` naming Cargo.toml.
    let prep_refused = call_workspace(serde_json::json!({
        "action": "prepare",
        "workspace": directory,
        "target": "hypergraph",
        "embed_items": false,
    }))
    .await;
    assert_eq!(prep_refused["status"], "requires_setup", "{prep_refused}");
    assert_eq!(
        prep_refused["diagnostics"][0]["kind"], "requires_unit_inputs",
        "{prep_refused}"
    );

    // 3. Simulate `rmc-input-capture` for 2024 (NO `workspace(action="prepare")`!).
    write_capture("2024");

    // 4. Call ordinary `discover` -> MUST auto-rebuild the 2024 graph and serve it fresh!
    let disc_after = call_discover_overview().await;
    assert!(
        stale_markers(&disc_after).is_empty(),
        "ordinary discover after recapture must auto-rebuild and return fresh: {disc_after}"
    );
    assert_eq!(
        disc_after["data"]["readiness"]["hypergraph"]["state"], "ready",
        "{disc_after}"
    );

    let store = runtime.workspace_graph_store(&admitted).unwrap();
    let current = rmc_graph_store::open_current(&store).unwrap().unwrap();
    assert_eq!(
        current
            .manifest()
            .explicit_inputs
            .as_ref()
            .unwrap()
            .unit_inputs["units"][0]["edition"],
        "2024",
        "CURRENT snapshot must now be the rebuilt 2024 graph"
    );
}
