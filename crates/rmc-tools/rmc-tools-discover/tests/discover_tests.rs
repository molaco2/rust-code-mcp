// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::params::DiscoverRequest;

#[tokio::test]
async fn missing_snapshot_returns_structured_setup_diagnostic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let locks = graph_runtime().workspace_locks().clone();
    let result = discover(
        DiscoverParams {
            workspace: temp.path().display().to_string(),
            request: DiscoverRequest::Lookup(crate::params::LookupParams {
                name: "missing::Thing".to_string(),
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
        graph_runtime(),
        &locks,
        None,
    )
    .await
    .expect("discover should return structured response");
    let body = text(&result);
    let json: serde_json::Value = serde_json::from_str(&body).expect("discover JSON");
    assert_eq!(
        json["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{body}"
    );
    assert_eq!(json["diagnostics"][0]["field"], "workspace", "{body}");
    assert_eq!(
        json["diagnostics"][0]["fix"],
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

#[test]
fn structural_patterns_validation_accepts_only_function_body_pattern() {
    let invalid_roles = [
        StructuralRole::DeadPub,
        StructuralRole::MutStatic,
        StructuralRole::MissingDocs,
        StructuralRole::MissingRequiredDerive,
        StructuralRole::Recursion,
        StructuralRole::PubUsePubType,
        StructuralRole::Unsafe,
        StructuralRole::UnboundedChannel,
    ];
    for role in invalid_roles {
        let params = StructuralParams {
            role,
            scope: None,
            item_kinds: None,
            required_derives: None,
            include_tests: None,
            skip_tests: None,
            patterns: Some(vec![crate::params::FunctionBodyPattern::Unwrap]),
            estimate_only: None,
            max_scan_items: None,
            consumer_target_kinds: None,
            target_kinds: None,
            source_scope: None,
            include_examples: None,
            include_bounded: None,
            pub_only: None,
            max_cycle_length: None,
        };
        let err = validate_structural_params(&params)
            .expect_err("patterns must be rejected for non-function-body structural roles");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        let message = err.message.as_ref();
        // On-point slice 6a: the one wording of the mistake names the field path.
        assert!(message.contains("request.params.patterns"), "{message}");
        assert!(message.contains("function_body_pattern"), "{message}");
        assert!(message.contains(structural_role_name(role)), "{message}");
        let data = err.data.as_ref().expect("error data");
        assert_eq!(data["kind"], "option_not_applicable");
        assert_eq!(data["field"], "request.params.patterns");
    }

    let params = StructuralParams {
        role: StructuralRole::FunctionBodyPattern,
        scope: None,
        item_kinds: None,
        required_derives: None,
        include_tests: None,
        skip_tests: None,
        patterns: Some(vec![crate::params::FunctionBodyPattern::Unwrap]),
        estimate_only: None,
        max_scan_items: None,
        consumer_target_kinds: None,
        target_kinds: None,
        source_scope: None,
        include_examples: None,
        include_bounded: None,
        pub_only: None,
        max_cycle_length: None,
    };
    validate_structural_params(&params)
        .expect("function_body_pattern is the only structural role that accepts patterns");
}

#[tokio::test]
async fn structural_patterns_invalid_role_fails_before_readiness_work() {
    let temp = tempfile::tempdir().expect("tempdir");
    let locks = graph_runtime().workspace_locks().clone();
    let err = discover_with_freshness(
        DiscoverParams {
            workspace: temp.path().display().to_string(),
            request: DiscoverRequest::Structural(StructuralParams {
                role: StructuralRole::MissingDocs,
                scope: None,
                item_kinds: None,
                required_derives: None,
                include_tests: None,
                skip_tests: None,
                patterns: Some(vec![crate::params::FunctionBodyPattern::Unwrap]),
                consumer_target_kinds: None,
                target_kinds: None,
                source_scope: None,
                include_examples: None,
                estimate_only: None,
                max_scan_items: None,
                include_bounded: None,
                pub_only: None,
                max_cycle_length: None,
            }),
            allow_stale_snapshot: None,
            include_coverage: None,
            pagination: Default::default(),
        },
        graph_runtime(),
        &locks,
        None,
        ReadFreshness::PendingOrInterrupted,
    )
    .await
    .expect_err("invalid structural patterns should fail before freshness diagnostics");
    assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    let message = err.message.as_ref();
    assert!(message.contains("request.params.patterns"), "{message}");
    assert!(message.contains("missing_docs"), "{message}");
}

#[tokio::test]
async fn pending_or_interrupted_freshness_refuses_with_setup_diagnostic() {
    let temp = tempfile::tempdir().expect("tempdir");
    let locks = graph_runtime().workspace_locks().clone();
    let result = discover_with_freshness(
        DiscoverParams {
            workspace: temp.path().display().to_string(),
            request: DiscoverRequest::Lookup(crate::params::LookupParams {
                name: "missing::Thing".to_string(),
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
        graph_runtime(),
        &locks,
        None,
        ReadFreshness::PendingOrInterrupted,
    )
    .await
    .expect("discover should return structured freshness refusal");
    let body = text(&result);
    let json: serde_json::Value = serde_json::from_str(&body).expect("discover JSON");
    assert_eq!(
        json["status"],
        serde_json::json!({ "answered": false, "complete": false, "exhaustive": false }),
        "{body}"
    );
    assert_eq!(
        json["diagnostics"][0]["kind"], "read_freshness_refusal",
        "{body}"
    );
    assert_eq!(
        json["diagnostics"][0]["session_freshness"], "pending_or_interrupted",
        "{body}"
    );
    assert_eq!(json["diagnostics"][0]["field"], "workspace", "{body}");
    assert_eq!(
        json["diagnostics"][0]["fix"],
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

#[test]
fn slice2_request_validation_enforces_role_specific_fields() {
    // 1. forbidden_dependencies requires rules; other aggregate roles refuse rules.
    let missing_rules = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::ForbiddenDependencies,
        scope: None,
        crate_names: None,
        sort_by: None,
        source_scope: None,
        include_symbols: None,
        symbol_limit: None,
        symbol_offset: None,
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&missing_rules).is_err());

    let valid_rules = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::ForbiddenDependencies,
        scope: None,
        crate_names: None,
        sort_by: None,
        source_scope: None,
        include_symbols: None,
        symbol_limit: None,
        symbol_offset: None,
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: Some(Vec::new()),
    });
    assert!(validate_discover_request(&valid_rules).is_ok());

    for role in [
        StructuralAggregateRole::CrateMetrics,
        StructuralAggregateRole::CrateEdges,
        StructuralAggregateRole::NameCollisions,
        StructuralAggregateRole::DeadPubReport,
    ] {
        let bad = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
            role,
            scope: None,
            crate_names: None,
            sort_by: None,
            source_scope: None,
            include_symbols: None,
            symbol_limit: None,
            symbol_offset: None,
            include_variants: None,
            include_tests: None,
            include_examples: None,
            rules: Some(Vec::new()),
        });
        assert!(
            validate_discover_request(&bad).is_err(),
            "rules must be rejected for {role:?}"
        );
    }

    // 2. include_bounded is only allowed on unbounded_channel.
    let mk_structural =
        |role: StructuralRole, include_bounded: Option<bool>, pub_only: Option<bool>| {
            StructuralParams {
                role,
                scope: None,
                item_kinds: None,
                required_derives: None,
                include_tests: None,
                skip_tests: None,
                patterns: None,
                include_examples: None,
                estimate_only: None,
                max_scan_items: None,
                consumer_target_kinds: None,
                target_kinds: None,
                source_scope: None,
                include_bounded,
                pub_only,
                max_cycle_length: None,
            }
        };
    assert!(
        validate_structural_params(&mk_structural(
            StructuralRole::UnboundedChannel,
            Some(true),
            None
        ))
        .is_ok()
    );
    assert!(
        validate_structural_params(&mk_structural(StructuralRole::Unsafe, Some(true), None))
            .is_err()
    );

    // 3. pub_only is only allowed on missing_required_derive.
    assert!(
        validate_structural_params(&mk_structural(
            StructuralRole::MissingRequiredDerive,
            None,
            Some(false)
        ))
        .is_ok()
    );
    assert!(
        validate_structural_params(&mk_structural(
            StructuralRole::MissingDocs,
            None,
            Some(false)
        ))
        .is_err()
    );

    // 4. max_cycle_length is only allowed on recursion.
    let mut recursion = mk_structural(StructuralRole::Recursion, None, None);
    recursion.max_cycle_length = Some(8);
    assert!(validate_structural_params(&recursion).is_ok());
    let mut non_recursion = mk_structural(StructuralRole::Unsafe, None, None);
    non_recursion.max_cycle_length = Some(8);
    assert!(validate_structural_params(&non_recursion).is_err());

    // 5. symbol_limit/symbol_offset require crate_edges + include_symbols=true;
    //    sort_by is only valid on crate_metrics; source_scope only on name_collisions.
    let valid_edge_paging = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::CrateEdges,
        scope: None,
        crate_names: None,
        sort_by: None,
        source_scope: None,
        include_symbols: Some(true),
        symbol_limit: Some(0),
        symbol_offset: Some(0),
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&valid_edge_paging).is_ok());
    let missing_include_symbols = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::CrateEdges,
        scope: None,
        crate_names: None,
        sort_by: None,
        source_scope: None,
        include_symbols: Some(false),
        symbol_limit: Some(10),
        symbol_offset: None,
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&missing_include_symbols).is_err());
    let wrong_summary_role = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::CrateMetrics,
        scope: None,
        crate_names: None,
        sort_by: None,
        source_scope: None,
        include_symbols: Some(true),
        symbol_limit: None,
        symbol_offset: Some(5),
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&wrong_summary_role).is_err());

    let valid_sort = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::CrateMetrics,
        scope: None,
        crate_names: None,
        sort_by: Some(crate::params::CrateMetricSortBy::Instability),
        source_scope: None,
        include_symbols: None,
        symbol_limit: None,
        symbol_offset: None,
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&valid_sort).is_ok());
    let bad_sort_role = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::CrateEdges,
        scope: None,
        crate_names: None,
        sort_by: Some(crate::params::CrateMetricSortBy::Name),
        source_scope: None,
        include_symbols: None,
        symbol_limit: None,
        symbol_offset: None,
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&bad_sort_role).is_err());

    let valid_overlap_scope = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::NameCollisions,
        scope: None,
        crate_names: None,
        sort_by: None,
        source_scope: Some("local_no_vendor".to_string()),
        include_symbols: None,
        symbol_limit: None,
        symbol_offset: None,
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&valid_overlap_scope).is_ok());
    let bad_overlap_scope = DiscoverRequest::StructuralSummary(StructuralSummaryParams {
        role: StructuralAggregateRole::NameCollisions,
        scope: None,
        crate_names: None,
        sort_by: None,
        source_scope: Some("bogus".to_string()),
        include_symbols: None,
        symbol_limit: None,
        symbol_offset: None,
        include_variants: None,
        include_tests: None,
        include_examples: None,
        rules: None,
    });
    assert!(validate_discover_request(&bad_overlap_scope).is_err());

    for (raw, expect_ok) in [
        (
            serde_json::json!({"role":"crate_edges","crate_names":["a","b"]}),
            true,
        ),
        (
            serde_json::json!({"role":"crate_edges","crate_names":[]}),
            false,
        ),
        (
            serde_json::json!({"role":"crate_metrics","crate_names":["a"]}),
            false,
        ),
        (
            serde_json::json!({"role":"crate_edges","crate_names":["b"],"scope":{"crate_name":"a"}}),
            false,
        ),
        (
            serde_json::json!({"role":"crate_edges","crate_names":["b"],"scope":{"module":"a::m"}}),
            false,
        ),
    ] {
        let req = DiscoverRequest::StructuralSummary(serde_json::from_value(raw).unwrap());
        assert_eq!(validate_discover_request(&req).is_ok(), expect_ok);
    }

    // 6. cluster purpose/output_mode reject unknown values at boundary parse time.
    let parse_cluster = |params: serde_json::Value| {
        let args = serde_json::json!({
            "workspace": "/tmp/ws",
            "request": { "mode": "cluster", "params": params }
        });
        crate::params::parse_discover_params_v2(args.as_object().cloned().unwrap())
    };
    assert!(
        parse_cluster(serde_json::json!({ "substrate": "items", "purpose": "duplicate_pairs" }))
            .is_ok()
    );
    assert!(
        parse_cluster(serde_json::json!({ "substrate": "items", "purpose": "bogus" })).is_err()
    );
    assert!(
        parse_cluster(serde_json::json!({ "substrate": "items", "output_mode": "bogus" })).is_err()
    );
}

/// End-to-end tests of the `discover` endpoint on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use rmc_tools_test_support::on_point_fixture::{OnPoint, off_runtime, tool_json, v2_flat_json};
    use serde_json::{Value, json};

    /// One `discover` call through the endpoint of this crate, on `fixture`.
    async fn discover_on(fixture: &OnPoint, request: Value) -> Value {
        let arguments = json!({ "workspace": fixture.directory(), "request": request });
        match serde_json::from_value::<crate::params::DiscoverParams>(arguments) {
            Ok(params) => {
                let runtime = fixture.runtime();
                v2_flat_json(
                    super::discover(params, runtime, runtime.workspace_locks(), None).await,
                )
            }
            Err(error) => json!({ "error": { "code": -32602, "message": error.to_string() } }),
        }
    }

    fn unknown_crate() -> Value {
        json!({
            "mode": "lookup",
            "params": { "name": "data_dir", "fuzzy": true, "scope": { "crate_name": "no_such_crate" } }
        })
    }

    #[tokio::test]
    async fn positive_an_unknown_crate_is_rejected_on_a_fresh_snapshot() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let response = discover_on(fixture, unknown_crate()).await;
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("unknown crate `no_such_crate`"))
        );
    }

    #[tokio::test]
    async fn defect_0a_08_14_a_value_error_is_not_hidden_by_a_stale_snapshot() {
        // A copy of its own: one source file is edited after the build, and the background build
        // of the edit does not finish within the call's wait, as a 25 s wait does on the reviewed
        // workspace. Since slice 2 the stale snapshot is answered (marked) while the build runs.
        let fixture = off_runtime(|| OnPoint::build("stale"));
        let file = "crates/config/src/paths.rs";
        fixture.write(
            file,
            &format!("{}\n// An edit after the build.\n", fixture.read(file)),
        );
        let mut limits = rmc_runtime::interactive_auto_build_limits();
        limits.max_elapsed = std::time::Duration::from_millis(1);
        let runtime = fixture.runtime();
        let ensured = runtime
            .ensure_graph_ready_with_custom_limits(
                runtime.workspace_locks(),
                &fixture.workspace(),
                fixture.root(),
                false,
                None,
                limits,
            )
            .await
            .expect("ensure graph ready");
        assert!(
            matches!(
                ensured,
                rmc_runtime::EnsureGraphReady::Ready {
                    auto_built: false,
                    ..
                }
            ),
            "the stale snapshot is answered while its rebuild runs: {ensured:?}"
        );
        drop(ensured);
        let response = discover_on(&fixture, unknown_crate()).await;
        assert_ne!(response["status"], "requires_setup", "{response:#}");
        assert!(
            response
                .to_string()
                .contains("unknown crate `no_such_crate`"),
            "the value error: {response:#}"
        );
        settle(&fixture).await;
    }

    // ---- On-point slice 2: freshness (proposal section 8) -------------------------------------

    use rmc_tools_test_support::on_point_fixture::{MockOpenRouter, VOYAGE_PROFILE};
    use std::time::Duration;

    /// The file that the freshness tests edit in their own copies.
    const EDITED: &str = "crates/config/src/paths.rs";

    fn append(fixture: &OnPoint, file: &str, text: &str) {
        fixture.write(file, &format!("{}{text}", fixture.read(file)));
    }

    fn lookup(name: &str) -> Value {
        json!({ "mode": "lookup", "params": { "name": name } })
    }

    /// Wait for the background build of the copy, so no build outlives its test.
    async fn settle(fixture: &OnPoint) {
        assert!(
            fixture
                .runtime()
                .wait_for_background_build(&fixture.workspace(), Duration::from_secs(300))
                .await,
            "the background build ends"
        );
    }

    /// The `stale_answer` marker of a response, if it has one.
    fn stale_answer(response: &Value) -> Option<&Value> {
        response["diagnostics"]
            .as_array()?
            .iter()
            .find(|diagnostic| diagnostic["kind"] == "stale_answer")
    }

    /// Run a `setup_action` as a client does: the `workspace` tool with its arguments.
    async fn follow(fixture: &OnPoint, setup_action: &Value) -> Value {
        assert_eq!(setup_action["tool"], "workspace", "{setup_action:#}");
        let params: rmc_tools_lifecycle::params::WorkspaceParams =
            serde_json::from_value(setup_action["arguments"].clone())
                .unwrap_or_else(|error| panic!("the step parses ({error}): {setup_action:#}"));
        tool_json(
            rmc_tools_lifecycle::workspace::workspace(params, fixture.runtime(), |_| {
                Err(rmcp::ErrorData::internal_error(
                    "no tool surface in this test",
                    None,
                ))
            })
            .await,
        )
    }

    /// Exit criteria 1 and 2 of section 8: after a one-file edit the next call answers, stale with
    /// the changed file named (the build has not finished), and a stale answer never says `ok`
    /// without the marker. After the rebuild the call answers fresh.
    #[tokio::test]
    async fn positive_after_a_one_file_edit_the_next_call_answers_stale_with_the_file_named() {
        let fixture = off_runtime(|| OnPoint::build("edit"));
        fixture
            .runtime()
            .set_auto_build_wait_for_test(Some(Duration::ZERO));
        append(
            &fixture,
            EDITED,
            "\npub fn slice_two_marker() -> u32 { 2 }\n",
        );

        let existing = discover_on(&fixture, lookup("config::paths::data_dir")).await;
        assert_eq!(
            existing["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true }),
            "{existing:#}"
        );
        let marker = stale_answer(&existing)
            .unwrap_or_else(|| panic!("a stale `ok` carries the marker: {existing:#}"));
        assert_eq!(marker["changed_files"], json!([EDITED]), "{marker:#}");
        assert_eq!(marker["changed_file_count"], 1, "{marker:#}");
        assert_eq!(marker["rebuild"]["state"], "running", "{marker:#}");
        assert!(
            marker["message"].as_str().is_some_and(|message| message
                .starts_with("answered from the last published snapshot")
                && !message.contains(EDITED)),
            "kNN fix 6.1: message must not repeat changed_files: {marker:#}"
        );
        assert_eq!(
            serde_json::to_string(&marker)
                .unwrap()
                .matches(EDITED)
                .count(),
            1,
            "changed file must appear exactly once in stale_answer: {marker:#}"
        );

        let missing = discover_on(&fixture, lookup("config::paths::slice_two_marker")).await;
        assert_ne!(missing["status"], "requires_setup", "{missing:#}");
        assert!(
            stale_answer(&missing).is_some(),
            "a miss on the stale snapshot says that it is stale: {missing:#}"
        );

        settle(&fixture).await;
        fixture.runtime().set_auto_build_wait_for_test(None);
        let fresh = discover_on(&fixture, lookup("config::paths::slice_two_marker")).await;
        assert_eq!(
            fresh["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true }),
            "{fresh:#}"
        );
        assert!(stale_answer(&fresh).is_none(), "{fresh:#}");
        assert!(matches!(
            fixture
                .runtime()
                .background_build_status(&fixture.workspace()),
            Some(rmc_runtime::BackgroundBuildStatus {
                rebuild: rmc_runtime::RebuildState::Idle,
                last: Some(rmc_runtime::BackgroundBuildEnd::Published { .. }),
            })
        ));
    }

    /// Exit criteria 3 and 4 of section 8: with no snapshot, a call whose wait ends before the
    /// first build gets `requires_setup` naming a step that works (prepare with `embed_items` and
    /// the request's profile); the step, run as given, makes the same call answer.
    #[tokio::test]
    async fn positive_requires_setup_names_a_step_that_works() {
        let fixture = off_runtime(|| OnPoint::copy("unbuilt"));
        let mock = MockOpenRouter::start();
        fixture
            .runtime()
            .set_auto_build_wait_for_test(Some(Duration::ZERO));
        let request = json!({
            "mode": "similar_to",
            "params": {
                "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                "embedding_profile": VOYAGE_PROFILE,
            }
        });
        let refused = discover_on(&fixture, request.clone()).await;
        assert_eq!(
            refused["status"],
            json!({ "answered": false, "complete": false, "exhaustive": false }),
            "{refused:#}"
        );
        let step = &refused["setup_action"];
        assert_eq!(step["arguments"]["action"], "prepare", "{refused:#}");
        assert_eq!(step["arguments"]["embed_items"], true, "{refused:#}");
        assert_eq!(
            step["arguments"]["embedding_profile"], VOYAGE_PROFILE,
            "{refused:#}"
        );
        assert!(
            refused["diagnostics"][0]["message"]
                .as_str()
                .is_some_and(|message| message.contains("runs in the background")),
            "{refused:#}"
        );

        // The timeout is not remembered: a call with a normal wait joins the running build.
        fixture.runtime().set_auto_build_wait_for_test(None);
        let prepared = follow(&fixture, step).await;
        assert!(prepared.get("error").is_none(), "{prepared:#}");
        let answered = discover_on(&fixture, request).await;
        assert_eq!(answered["status"]["answered"], true, "{answered:#}");
        assert!(
            answered
                .to_string()
                .contains("coord_tools::requests::CoordPauseAgent::new"),
            "{answered:#}"
        );
        settle(&fixture).await;
        drop(mock);
    }

    /// Exit criterion 5 of section 8: after a rebuild, `similar_to` and `cluster` answer with the
    /// carried vectors, and no embedding request reaches the provider.
    #[tokio::test]
    async fn positive_after_a_rebuild_similar_to_and_cluster_answer_without_a_paid_call() {
        let fixture = off_runtime(|| OnPoint::copy("carry"));
        let cluster_request = json!({
            "mode": "cluster",
            "params": { "substrate": "functions", "embedding_profile": VOYAGE_PROFILE }
        });
        let cluster_before = {
            let mock = MockOpenRouter::start();
            let prepared = follow(
                &fixture,
                &json!({
                    "tool": "workspace",
                    "arguments": {
                        "workspace": fixture.directory(),
                        "action": "prepare",
                        "embed_items": true,
                        "embedding_profile": VOYAGE_PROFILE,
                    }
                }),
            )
            .await;
            assert!(prepared.get("error").is_none(), "{prepared:#}");
            assert!(mock.requests() > 0, "the first warm-up embeds the items");
            discover_on(&fixture, cluster_request.clone()).await
        };
        assert!(
            cluster_before
                .to_string()
                .contains("agent::turn::streaming::send_event"),
            "the control: the mock family of send_event clusters before the edit: {cluster_before:#}"
        );

        append(&fixture, EDITED, "\npub fn carry_marker() {}\n");
        let _ = discover_on(&fixture, lookup("config::paths::carry_marker")).await;
        settle(&fixture).await;
        let carry = match fixture
            .runtime()
            .background_build_status(&fixture.workspace())
        {
            Some(rmc_runtime::BackgroundBuildStatus {
                last:
                    Some(rmc_runtime::BackgroundBuildEnd::Published {
                        embedding_carry, ..
                    }),
                ..
            }) => embedding_carry,
            other => panic!("the rebuild published: {other:?}"),
        };
        let voyage = carry
            .iter()
            .find(|report| report.embedding_profile.as_deref() == Some(VOYAGE_PROFILE))
            .unwrap_or_else(|| panic!("the voyage vectors were carried: {carry:?}"));
        assert!(voyage.carried_over_units > 0, "{voyage:?}");
        assert!(
            voyage.missing_items <= 2,
            "only the edited items miss a vector: {voyage:?}"
        );

        let mock = MockOpenRouter::start();
        let similar = discover_on(
            &fixture,
            json!({
                "mode": "similar_to",
                "params": {
                    "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                    "embedding_profile": VOYAGE_PROFILE,
                }
            }),
        )
        .await;
        // The items of the edited file have no vector yet, so the coverage is partial; every
        // other item answers from the carried vectors.
        assert_eq!(similar["status"]["answered"], true, "{similar:#}");
        assert!(stale_answer(&similar).is_none(), "{similar:#}");
        assert!(
            similar
                .to_string()
                .contains("coord_tools::requests::CoordPauseAgent::new"),
            "{similar:#}"
        );
        let cluster = discover_on(&fixture, cluster_request).await;
        assert_eq!(cluster["status"]["answered"], true, "{cluster:#}");
        assert_eq!(
            cluster["candidates"], cluster_before["candidates"],
            "the same clusters as before the edit: {cluster:#}"
        );
        assert_eq!(mock.requests(), 0, "no provider call after the rebuild");
    }

    /// Safety requirement 3: a shutdown during a real background build leaves no half-published
    /// snapshot and no held lock, and the next call builds again.
    #[tokio::test]
    async fn positive_a_shutdown_during_a_background_build_leaves_no_half_publication() {
        let fixture = off_runtime(|| OnPoint::build("shutdown"));
        let before = fixture.snapshot().graph_id().to_string();
        let workspace = fixture.workspace();
        append(&fixture, EDITED, "\npub fn shutdown_marker() {}\n");
        fixture
            .runtime()
            .set_auto_build_wait_for_test(Some(Duration::ZERO));
        let _ = discover_on(&fixture, lookup("config::paths::data_dir")).await;
        assert!(fixture.runtime().background_build_running(&workspace));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let report = fixture
            .runtime()
            .shutdown_background_builds(Duration::from_secs(120))
            .await;
        assert_eq!(report.cancelled, 1, "{report:?}");
        assert_eq!(report.joined, 1, "{report:?}");
        assert!(!report.timed_out, "{report:?}");

        let store = fixture.graph_store();
        assert!(!rmc_graph_store::publication_pending(&store).unwrap());
        let current = fixture.snapshot();
        if current.graph_id() != before {
            // The build reached its publication before the cancel: a whole, fresh snapshot.
            let workspace_fingerprint =
                rmc_graph_store::compute_fingerprint_for_manifest(&workspace, current.manifest())
                    .unwrap();
            assert_eq!(current.fingerprint(), workspace_fingerprint);
        }
        drop(current);
        fixture
            .runtime()
            .edit_sessions()
            .lease_for_workspace(&workspace, fixture.runtime().artifact_root())
            .expect("no writer lease is held after the shutdown");

        fixture.runtime().set_auto_build_wait_for_test(None);
        let fresh = discover_on(&fixture, lookup("config::paths::shutdown_marker")).await;
        settle(&fixture).await;
        let fresh = if stale_answer(&fresh).is_some() {
            discover_on(&fixture, lookup("config::paths::shutdown_marker")).await
        } else {
            fresh
        };
        assert_eq!(
            fresh["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true }),
            "{fresh:#}"
        );
        assert!(stale_answer(&fresh).is_none(), "{fresh:#}");
    }

    /// Safety requirement 4: a source edit during a background build is never answered as fresh
    /// by the snapshot of the older source: an answer without the stale marker holds the edit.
    #[tokio::test]
    async fn positive_an_edit_during_a_background_build_is_never_answered_as_fresh() {
        let fixture = off_runtime(|| OnPoint::build("midedit"));
        fixture
            .runtime()
            .set_auto_build_wait_for_test(Some(Duration::ZERO));
        append(&fixture, EDITED, "\npub fn first_marker() {}\n");
        let _ = discover_on(&fixture, lookup("config::paths::data_dir")).await;
        assert!(
            fixture
                .runtime()
                .background_build_running(&fixture.workspace())
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        append(&fixture, EDITED, "\npub fn second_marker() {}\n");
        settle(&fixture).await;

        let answer = discover_on(&fixture, lookup("config::paths::second_marker")).await;
        if stale_answer(&answer).is_none() {
            assert_eq!(
                answer["status"],
                json!({ "answered": true, "complete": true, "exhaustive": true }),
                "an unmarked answer is fresh and holds the edit: {answer:#}"
            );
        }
        settle(&fixture).await;
        fixture.runtime().set_auto_build_wait_for_test(None);
        let mut fresh = discover_on(&fixture, lookup("config::paths::second_marker")).await;
        for _ in 0..2 {
            if stale_answer(&fresh).is_none() {
                break;
            }
            settle(&fixture).await;
            fresh = discover_on(&fixture, lookup("config::paths::second_marker")).await;
        }
        assert_eq!(
            fresh["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true }),
            "{fresh:#}"
        );
        assert!(stale_answer(&fresh).is_none(), "{fresh:#}");
        settle(&fixture).await;
    }

    async fn discover_args(fixture: &OnPoint, arguments: Value) -> Value {
        let params = serde_json::from_value(arguments).expect("valid discover params");
        let runtime = fixture.runtime();
        v2_flat_json(super::discover(params, runtime, runtime.workspace_locks(), None).await)
    }

    async fn discover_paged(
        fixture: &OnPoint,
        request: Value,
        offset: usize,
        limit: usize,
    ) -> Value {
        let ws = fixture.directory();
        discover_args(
            fixture,
            json!({ "workspace": ws, "request": request, "offset": offset, "limit": limit }),
        )
        .await
    }

    #[tokio::test]
    async fn all_discover_item_modes_emit_signature() {
        let fixture = off_runtime(|| OnPoint::copy("sigs"));
        // Seed mock embeddings so `cluster` answers offline with zero network calls.
        {
            let _mock = MockOpenRouter::start();
            let prepared = follow(
                &fixture,
                &json!({
                    "tool": "workspace",
                    "arguments": {
                        "workspace": fixture.directory(),
                        "action": "prepare",
                        "embed_items": true,
                        "embedding_profile": VOYAGE_PROFILE,
                    }
                }),
            )
            .await;
            assert!(prepared.get("error").is_none(), "{prepared:#}");
        }

        // 1. by_content(exact_literal): owned hits retain declaration_node_id across hit spans.
        let exact = discover_on(
            &fixture,
            json!({
                "mode": "by_content",
                "params": { "kind": "exact_literal", "query": "STORE_DIR_ENV" }
            }),
        )
        .await;
        let owned_exact: Vec<&Value> = exact["candidates"]
            .as_array()
            .expect("exact candidates")
            .iter()
            .filter(|c| c.get("qualified_name").is_some())
            .collect();
        assert!(!owned_exact.is_empty(), "{exact:#}");
        for row in owned_exact {
            assert!(
                row["signature"].as_str().is_some_and(|s| !s.is_empty()),
                "exact_literal owned row must carry signature: {row:#}"
            );
        }

        // 2. cluster (SimilarityItem rows)
        let cluster = discover_on(
            &fixture,
            json!({
                "mode": "cluster",
                "params": { "substrate": "functions", "embedding_profile": VOYAGE_PROFILE }
            }),
        )
        .await;
        let cluster_rows = cluster["candidates"]
            .as_array()
            .expect("cluster candidates");
        assert!(!cluster_rows.is_empty(), "{cluster:#}");
        for row in cluster_rows {
            assert!(
                row["signature"].as_str().is_some_and(|s| !s.is_empty()),
                "cluster row must carry signature: {row:#}"
            );
        }

        // 3. by_attribute
        let attr = discover_on(
            &fixture,
            json!({
                "mode": "by_attribute",
                "params": {
                    "pattern": "dropped under backpressure",
                    "scope": { "crate_name": "agent" },
                    "include_doc_matches": true
                }
            }),
        )
        .await;
        let attr_rows = attr["candidates"]
            .as_array()
            .unwrap_or_else(|| panic!("attr candidates: {attr:#}"));
        assert!(!attr_rows.is_empty(), "{attr:#}");
        for row in attr_rows {
            assert!(
                row["signature"].as_str().is_some_and(|s| !s.is_empty()),
                "by_attribute row must carry signature: {row:#}"
            );
        }

        // 4. structural (missing_docs)
        let docs = discover_on(
            &fixture,
            json!({
                "mode": "structural",
                "params": { "role": "missing_docs" }
            }),
        )
        .await;
        let docs_rows = docs["candidates"]
            .as_array()
            .unwrap_or_else(|| panic!("missing_docs candidates: {docs:#}"));
        assert!(!docs_rows.is_empty(), "{docs:#}");
        for row in docs_rows {
            assert!(
                row["signature"].as_str().is_some_and(|s| !s.is_empty()),
                "structural(missing_docs) row must carry signature: {row:#}"
            );
        }

        // 5. structural_summary(dead_pub_report)
        let dead = discover_on(
            &fixture,
            json!({
                "mode": "structural_summary",
                "params": { "role": "dead_pub_report" }
            }),
        )
        .await;
        let dead_rows = dead["candidates"]
            .as_array()
            .unwrap_or_else(|| panic!("dead_pub_report candidates: {dead:#}"));
        assert!(!dead_rows.is_empty(), "{dead:#}");
        for row in dead_rows {
            assert!(
                row["signature"].as_str().is_some_and(|s| !s.is_empty()),
                "dead_pub_report row must carry signature: {row:#}"
            );
        }

        // 6. list_contents
        let contents = discover_on(
            &fixture,
            json!({
                "mode": "list_contents",
                "params": { "target": { "qualified_name": "config::paths" } }
            }),
        )
        .await;
        let content_rows = contents["candidates"]
            .as_array()
            .unwrap_or_else(|| panic!("list_contents candidates: {contents:#}"));
        assert!(!content_rows.is_empty(), "{contents:#}");
        for row in content_rows {
            assert!(
                row["signature"].as_str().is_some_and(|s| !s.is_empty()),
                "list_contents row must carry signature: {row:#}"
            );
        }
    }

    #[tokio::test]
    async fn discover_modes_order_by_matches_actual_row_order_across_pages() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();

        // 1. workspace_overview: landing (`lib_first_then_centrality_desc_then_name`) vs explicit kinds (`centrality_desc_then_name`).
        let ov_p1 = discover_paged(
            fixture,
            json!({ "mode": "workspace_overview", "params": {} }),
            0,
            2,
        )
        .await;
        let ov_p2 = discover_paged(
            fixture,
            json!({ "mode": "workspace_overview", "params": {} }),
            2,
            2,
        )
        .await;
        assert_eq!(
            ov_p1["page"]["order_by"], "lib_first_then_centrality_desc_then_name",
            "{ov_p1:#}"
        );
        let ov_key = |row: &Value| {
            let is_not_lib = row["target_kind"].as_str() != Some("lib");
            let centrality = row["details"]["centrality"].as_u64().unwrap_or(0);
            let name = row["qualified_name"].as_str().unwrap_or("").to_string();
            (is_not_lib, std::cmp::Reverse(centrality), name)
        };
        let ov_p1_last = ov_p1["candidates"].as_array().unwrap().last().unwrap();
        let ov_p2_first = ov_p2["candidates"].as_array().unwrap().first().unwrap();
        assert!(
            ov_key(ov_p1_last) <= ov_key(ov_p2_first),
            "workspace_overview page boundary out of order: {ov_p1_last:#} vs {ov_p2_first:#}"
        );

        let ov_explicit = discover_on(
            fixture,
            json!({
                "mode": "workspace_overview",
                "params": { "include_target_kinds": ["lib", "bin"] }
            }),
        )
        .await;
        assert_eq!(
            ov_explicit["page"]["order_by"], "centrality_desc_then_name",
            "{ov_explicit:#}"
        );

        // 2. lookup: fuzzy (`score_desc_then_name`) across pages + exact (`qualified_name`).
        let l_p1 = discover_paged(
            fixture,
            json!({ "mode": "lookup", "params": { "name": "dir", "fuzzy": true } }),
            0,
            2,
        )
        .await;
        let l_p2 = discover_paged(
            fixture,
            json!({ "mode": "lookup", "params": { "name": "dir", "fuzzy": true } }),
            2,
            2,
        )
        .await;
        assert_eq!(l_p1["page"]["order_by"], "score_desc_then_name", "{l_p1:#}");
        let l1_tail = l_p1["candidates"].as_array().unwrap().last().unwrap();
        let l2_head = l_p2["candidates"].as_array().unwrap().first().unwrap();
        let s1 = l1_tail["match"]["score"].as_f64().unwrap_or(0.0);
        let s2 = l2_head["match"]["score"].as_f64().unwrap_or(0.0);
        assert!(
            s1 > s2
                || ((s1 - s2).abs() < 1e-6
                    && l1_tail["qualified_name"].as_str() <= l2_head["qualified_name"].as_str()),
            "fuzzy lookup page boundary out of order: {l1_tail:#} vs {l2_head:#}"
        );

        let l_exact = discover_on(fixture, lookup("config::paths::data_dir")).await;
        assert_eq!(l_exact["page"]["order_by"], "qualified_name", "{l_exact:#}");

        // 3. by_content(exact_literal): `file_then_line` across pages.
        let c_p1 = discover_paged(
            fixture,
            json!({
                "mode": "by_content",
                "params": { "kind": "exact_literal", "query": "STORE_DIR_ENV" }
            }),
            0,
            2,
        )
        .await;
        let c_p2 = discover_paged(
            fixture,
            json!({
                "mode": "by_content",
                "params": { "kind": "exact_literal", "query": "STORE_DIR_ENV" }
            }),
            2,
            2,
        )
        .await;
        assert_eq!(c_p1["page"]["order_by"], "file_then_line", "{c_p1:#}");
        let c_key = |row: &Value| {
            (
                row["file"].as_str().unwrap_or("").to_string(),
                row["line_start"].as_u64().unwrap_or(0),
            )
        };
        assert!(
            c_key(c_p1["candidates"].as_array().unwrap().last().unwrap())
                <= c_key(c_p2["candidates"].as_array().unwrap().first().unwrap())
        );

        // 4. structural_summary(crate_metrics): `name` across pages.
        let m_p1 = discover_paged(
            fixture,
            json!({
                "mode": "structural_summary",
                "params": { "role": "crate_metrics", "sort_by": "name" }
            }),
            0,
            2,
        )
        .await;
        let m_p2 = discover_paged(
            fixture,
            json!({
                "mode": "structural_summary",
                "params": { "role": "crate_metrics", "sort_by": "name" }
            }),
            2,
            2,
        )
        .await;
        assert_eq!(m_p1["page"]["order_by"], "name", "{m_p1:#}");
        let m1_last = m_p1["summary"]["structural_aggregate"]["rows"]["metrics"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let m2_first = m_p2["summary"]["structural_aggregate"]["rows"]["metrics"]
            .as_array()
            .unwrap()
            .first()
            .unwrap();
        assert!(
            m1_last["crate_name"].as_str() <= m2_first["crate_name"].as_str(),
            "crate_metrics(name) page boundary out of order: {m1_last:#} vs {m2_first:#}"
        );

        // 5. structural(missing_docs): `file_then_span` across pages.
        let d_p1 = discover_paged(
            fixture,
            json!({ "mode": "structural", "params": { "role": "missing_docs" } }),
            0,
            2,
        )
        .await;
        let d_p2 = discover_paged(
            fixture,
            json!({ "mode": "structural", "params": { "role": "missing_docs" } }),
            2,
            2,
        )
        .await;
        assert_eq!(d_p1["page"]["order_by"], "file_then_span", "{d_p1:#}");
        let d_key = |row: &Value| {
            (
                row["file"].as_str().unwrap_or("").to_string(),
                row["byte_start"].as_u64().unwrap_or(0),
            )
        };
        assert!(
            d_key(d_p1["candidates"].as_array().unwrap().last().unwrap())
                <= d_key(d_p2["candidates"].as_array().unwrap().first().unwrap())
        );

        // 6. structural(recursion): verify `cycle_length_then_name` across a multi-cycle fixture.
        let rec_fixture = off_runtime(|| OnPoint::copy("rec-order"));
        append(
            &rec_fixture,
            EDITED,
            "\npub fn self_rec(n: u32) { if n > 0 { self_rec(n - 1); } }\n\
             pub fn mut_a(n: u32) { if n > 0 { mut_b(n - 1); } }\n\
             pub fn mut_b(n: u32) { if n > 0 { mut_a(n - 1); } }\n",
        );
        let _ = discover_on(&rec_fixture, lookup("config::paths::self_rec")).await;
        settle(&rec_fixture).await;
        let r_p1 = discover_paged(
            &rec_fixture,
            json!({ "mode": "structural", "params": { "role": "recursion" } }),
            0,
            1,
        )
        .await;
        let r_p2 = discover_paged(
            &rec_fixture,
            json!({ "mode": "structural", "params": { "role": "recursion" } }),
            1,
            1,
        )
        .await;
        assert_eq!(
            r_p1["page"]["order_by"], "cycle_length_then_name",
            "{r_p1:#}"
        );
        let r1 = &r_p1["candidates"][0];
        let r2 = &r_p2["candidates"][0];
        let r_key = |row: &Value| {
            (
                row["details"]["cycle_length"].as_u64().unwrap_or(0),
                row["qualified_name"].as_str().unwrap_or("").to_string(),
            )
        };
        assert!(
            r_key(r1) <= r_key(r2),
            "recursion page boundary out of order: {r1:#} vs {r2:#}"
        );
    }

    #[tokio::test]
    async fn reduced_coverage_automatically_attaches_readiness_diagnostics() {
        let (_temp, ws_path, runtime) =
            rmc_tools_test_support::static_reduced_coverage_fixture("discover-reduced-cov", |sc| {
                sc["uncached_registry_derives"] = json!(["fake_serde"])
            })
            .await;
        let params: crate::params::DiscoverParams = serde_json::from_value(json!({
            "workspace": ws_path.display().to_string(),
            "request": lookup("alpha"),
        }))
        .unwrap();
        let locks = runtime.workspace_locks().clone();
        let body = v2_flat_json(super::discover(params, &runtime, &locks, None).await);
        let diags = body["readiness"]["diagnostics"]
            .as_array()
            .expect("reduced_coverage must attach response.readiness");
        assert!(
            diags
                .iter()
                .filter_map(Value::as_str)
                .any(|d| d.contains("reduced static-plan coverage") && d.contains("fake_serde")),
            "{body:#}"
        );
    }

    #[tokio::test]
    async fn issue_06_workspace_overview_embedding_profile_and_readiness_nudge() {
        let (_temp, ws_path, runtime) =
            rmc_tools_test_support::static_reduced_coverage_fixture("discover-issue-06", |_| {})
                .await;
        let ws = ws_path.display().to_string();
        let overview = |params: Value| {
            let ws = ws.clone();
            let runtime = runtime.clone();
            async move {
                let p: crate::params::DiscoverParams = serde_json::from_value(json!({
                    "workspace": ws,
                    "request": { "mode": "workspace_overview", "params": params }
                }))
                .expect("valid workspace_overview params");
                v2_flat_json(super::discover(p, &runtime, runtime.workspace_locks(), None).await)
            }
        };

        // 1. Before any embeddings exist, omitted profile still emits local-cpu-small setup_action.
        let unembedded = overview(json!({ "include_readiness": true })).await;
        let item_emb = &unembedded["readiness"]["item_embeddings"];
        assert_eq!(item_emb["state"], "empty", "{unembedded:#}");
        assert!(item_emb.get("setup_action").is_some(), "{unembedded:#}");

        // Seed Voyage embeddings offline via loopback MockOpenRouter ($0.00 spend).
        {
            let _mock = MockOpenRouter::start();
            let prep: rmc_tools_lifecycle::params::WorkspaceParams =
                serde_json::from_value(json!({
                    "workspace": ws,
                    "action": "prepare",
                    "embed_items": true,
                    "embedding_profile": VOYAGE_PROFILE,
                }))
                .expect("prepare params");
            let prepared = tool_json(
                rmc_tools_lifecycle::workspace::workspace(prep, &runtime, |_| {
                    Err(rmcp::ErrorData::internal_error("no tool surface", None))
                })
                .await,
            );
            assert!(prepared.get("error").is_none(), "{prepared:#}");
        }

        // 2. Explicit ready profile auto-attaches readiness with no local-cpu-small nudge.
        let voyage = overview(json!({ "embedding_profile": VOYAGE_PROFILE })).await;
        let r = &voyage["readiness"];
        assert_eq!(r["active_embedding_profile"], VOYAGE_PROFILE, "{voyage:#}");
        assert_eq!(
            r["default_embedding_profile"], "local-cpu-small",
            "{voyage:#}"
        );
        assert_eq!(r["item_embeddings"]["state"], "ready", "{voyage:#}");
        assert!(
            r["item_embeddings"].get("setup_action").is_none(),
            "{voyage:#}"
        );

        // 3. Omitted profile suppresses local-cpu-small setup_action when another profile is ready.
        let omitted = overview(json!({ "include_readiness": true })).await;
        let r = &omitted["readiness"];
        assert_eq!(
            r["active_embedding_profile"], "local-cpu-small",
            "{omitted:#}"
        );
        assert_eq!(r["item_embeddings"]["state"], "empty", "{omitted:#}");
        assert!(
            r["item_embeddings"].get("setup_action").is_none(),
            "{omitted:#}"
        );
        assert_eq!(
            r["other_item_embeddings"][0]["state"], "ready",
            "{omitted:#}"
        );

        // 4. Explicit include_readiness=false emits request_notice: not_applied.
        let suppressed =
            overview(json!({ "include_readiness": false, "embedding_profile": VOYAGE_PROFILE }))
                .await;
        assert!(suppressed.get("readiness").is_none(), "{suppressed:#}");
        assert!(
            suppressed["diagnostics"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["kind"] == "request_notice"
                        && row["notice"] == "not_applied"
                        && row["field"] == "request.params.embedding_profile"
                })
            }),
            "{suppressed:#}"
        );

        // 5. Unknown embedding_profile refuses with structured unknown_value + accepted list.
        let invalid = overview(json!({ "embedding_profile": "not-a-profile" })).await;
        let data = &invalid["error"]["data"];
        assert_eq!(invalid["error"]["code"], -32602, "{invalid:#}");
        assert_eq!(data["kind"], "unknown_value", "{invalid:#}");
        assert_eq!(
            data["field"], "request.params.embedding_profile",
            "{invalid:#}"
        );
        let accepted = data["accepted"].as_array().expect("accepted profiles");
        assert!(
            accepted.iter().any(|v| v == "local-cpu-small")
                && accepted.iter().any(|v| v == VOYAGE_PROFILE),
            "{invalid:#}"
        );
    }

    #[tokio::test]
    async fn issue_11_structural_summary_answered_and_dead_pub_compact_default() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let ws = fixture.directory();

        let forbidden = discover_on(
            fixture,
            json!({
                "mode": "structural_summary",
                "params": {
                    "role": "forbidden_dependencies",
                    "rules": [
                        { "consumer": "config", "producer": "agent" },
                        { "consumer": "transport", "producer": "store" },
                    ]
                }
            }),
        )
        .await;
        assert_eq!(
            forbidden["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true })
        );
        let rows = &forbidden["summary"]["structural_aggregate"]["rows"];
        assert_eq!(
            rows["totals"],
            json!({ "rule_count": 2, "violation_count": 0 })
        );
        assert_eq!(rows["rules"][0]["verdict"], "pass");
        assert_eq!(rows["rules"][1]["verdict"], "pass");

        let req = json!({ "mode": "structural_summary", "params": { "role": "dead_pub_report" } });
        let default = discover_on(fixture, req.clone()).await;
        let full_50 = discover_paged(fixture, req.clone(), 0, 50).await;
        let compact = discover_args(
            fixture,
            json!({ "workspace": ws, "request": req, "summary": true }),
        )
        .await;
        assert_eq!(default["page"]["limit"], 10);
        assert_eq!(default["candidates"].as_array().unwrap().len(), 10);
        let cursor = default["page"]["next_cursor"]
            .as_str()
            .expect("next_cursor");
        let page2 = discover_args(
            fixture,
            json!({ "workspace": ws, "request": req, "cursor": cursor }),
        )
        .await;
        assert_eq!(page2["page"]["limit"], 10);
        assert_eq!(page2["page"]["offset"], 10);
        assert_ne!(
            default["candidates"][0]["qualified_name"],
            page2["candidates"][0]["qualified_name"]
        );

        assert_eq!(compact["candidates"], json!([]));
        assert_eq!(compact["page"]["returned"], 0);
        assert_eq!(compact["page"]["summary"], true);
        assert_eq!(compact["page"]["total"], default["page"]["total"]);
        assert_eq!(compact["status"]["answered"], true);
        let tok = |v: &Value| v["token_cost"].as_u64().expect("token_cost");
        assert!(tok(&compact) < tok(&default) && tok(&default) < tok(&full_50));
    }

    #[tokio::test]
    async fn issue_32_selective_bm25_and_embedding_assessment_preserves_readiness_parity() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();

        // Non-BM25, non-embedding modes omit readiness on the fresh happy path.
        let lookup = discover_on(
            fixture,
            json!({ "mode": "lookup", "params": { "name": "data_dir", "fuzzy": true } }),
        )
        .await;
        assert_eq!(lookup["status"]["answered"], true, "{lookup:#}");
        assert!(lookup.get("readiness").is_none(), "{lookup:#}");

        let overview_default = discover_on(
            fixture,
            json!({ "mode": "workspace_overview", "params": {} }),
        )
        .await;
        assert_eq!(
            overview_default["status"]["answered"], true,
            "{overview_default:#}"
        );
        assert!(
            overview_default.get("readiness").is_none(),
            "{overview_default:#}"
        );

        // workspace_overview(include_readiness=true) emits the full readiness block
        // including hypergraph, bm25_chunks, and item_embeddings.
        let overview_with_readiness = discover_on(
            fixture,
            json!({
                "mode": "workspace_overview",
                "params": { "include_readiness": true }
            }),
        )
        .await;
        let readiness = &overview_with_readiness["readiness"];
        assert!(
            readiness["hypergraph"].is_object(),
            "{overview_with_readiness:#}"
        );
        assert!(
            readiness["bm25_chunks"].is_object(),
            "{overview_with_readiness:#}"
        );
        assert!(
            readiness["item_embeddings"].is_object(),
            "{overview_with_readiness:#}"
        );

        // Lazy fallback on PendingOrInterrupted still observes BM25 and emits full readiness.
        let params: crate::params::DiscoverParams = serde_json::from_value(json!({
            "workspace": fixture.directory(),
            "request": { "mode": "lookup", "params": { "name": "data_dir", "fuzzy": true } }
        }))
        .unwrap();
        let pending_json = v2_flat_json(
            super::discover_with_freshness(
                params,
                fixture.runtime(),
                fixture.runtime().workspace_locks(),
                None,
                rmc_runtime::ReadFreshness::PendingOrInterrupted,
            )
            .await,
        );
        assert!(
            pending_json["readiness"]["bm25_chunks"].is_object(),
            "{pending_json:#}"
        );
        assert!(
            pending_json["readiness"]["item_embeddings"].is_object(),
            "{pending_json:#}"
        );
    }

    #[test]
    fn estimate_only_similarity_requests_skip_upfront_embedding_readiness() {
        let sim_est: crate::params::DiscoverRequest = serde_json::from_value(json!({
            "mode": "similar_to",
            "params": {
                "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                "estimate_only": true
            }
        }))
        .unwrap();
        let sim_live: crate::params::DiscoverRequest = serde_json::from_value(json!({
            "mode": "similar_to",
            "params": {
                "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" }
            }
        }))
        .unwrap();
        let cluster_est: crate::params::DiscoverRequest = serde_json::from_value(json!({
            "mode": "cluster",
            "params": { "substrate": "functions", "estimate_only": true }
        }))
        .unwrap();
        let cluster_live: crate::params::DiscoverRequest = serde_json::from_value(json!({
            "mode": "cluster",
            "params": { "substrate": "functions" }
        }))
        .unwrap();
        assert!(!super::request_needs_embedding_readiness(&sim_est));
        assert!(super::request_needs_embedding_readiness(&sim_live));
        assert!(!super::request_needs_embedding_readiness(&cluster_est));
        assert!(super::request_needs_embedding_readiness(&cluster_live));
    }

    #[tokio::test]
    async fn similar_to_and_cluster_estimate_only_answer_without_probing_embeddings() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let similar_est = discover_on(
            fixture,
            json!({
                "mode": "similar_to",
                "params": {
                    "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                    "estimate_only": true
                }
            }),
        )
        .await;
        assert_eq!(
            similar_est["work"]["estimate_only"], true,
            "{similar_est:#}"
        );
        assert_eq!(similar_est["work"]["scan"], "skipped", "{similar_est:#}");
        assert!(
            similar_est["work"]["estimated_scan_items"]
                .as_u64()
                .is_some_and(|n| n > 0),
            "{similar_est:#}"
        );
        assert!(similar_est.get("readiness").is_none(), "{similar_est:#}");

        let cluster_est = discover_on(
            fixture,
            json!({
                "mode": "cluster",
                "params": { "substrate": "functions", "estimate_only": true }
            }),
        )
        .await;
        assert_eq!(
            cluster_est["work"]["estimate_only"], true,
            "{cluster_est:#}"
        );
        assert_eq!(cluster_est["work"]["scan"], "skipped", "{cluster_est:#}");
        assert!(
            cluster_est["work"]["estimated_scan_items"]
                .as_u64()
                .is_some_and(|n| n > 0),
            "{cluster_est:#}"
        );
        assert!(cluster_est.get("readiness").is_none(), "{cluster_est:#}");
    }

    #[tokio::test]
    async fn issue_41_lean_default_limit_and_cursor_pagination_continuity() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let ws = fixture.directory();
        let req_body = json!({
            "mode": "list_contents",
            "params": {
                "target": { "qualified_name": "coord_tools" },
                "recursive": true,
                "include_modules": true,
                "include_tests": true
            }
        });
        let page1 = discover_on(fixture, req_body.clone()).await;
        assert_eq!(page1["page"]["limit"], 20, "{page1:#}");
        assert_eq!(page1["page"]["returned"], 20, "{page1:#}");
        assert_eq!(page1["page"]["has_more"], true, "{page1:#}");
        let cursor = page1["page"]["next_cursor"]
            .as_str()
            .expect("page1 next_cursor")
            .to_owned();

        let page2 = discover_args(
            fixture,
            json!({ "workspace": ws, "cursor": cursor, "request": req_body }),
        )
        .await;
        assert_eq!(page2["page"]["limit"], 20, "{page2:#}");
        assert_eq!(page2["page"]["offset"], 20, "{page2:#}");
        let names = |v: &Value| -> Vec<String> {
            v["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|c| c["qualified_name"].as_str().map(str::to_owned))
                .collect()
        };
        let p1_names = names(&page1);
        let p2_names = names(&page2);
        assert!(!p2_names.is_empty(), "{page2:#}");
        assert!(
            p2_names.iter().all(|name| !p1_names.contains(name)),
            "cursor page2 repeated page1 items: p1={p1_names:?} p2={p2_names:?}"
        );

        let all = discover_paged(fixture, req_body, 0, 100).await;
        assert_eq!(all["page"]["limit"], 100, "{all:#}");
        assert_eq!(all["page"]["has_more"], false, "{all:#}");
        assert_eq!(
            names(&all).len(),
            p1_names.len() + p2_names.len(),
            "{all:#}"
        );
    }

    #[tokio::test]
    async fn a_cursor_with_its_own_limit_and_offset_continues_and_another_limit_is_refused() {
        // 2026-12-14 (v7 runs p6b-v7-07-T #124, p7-v7-11-T #48): agents resend `limit` with the
        // cursor; the same value must continue the list, not fail with `cursor_conflict`.
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let ws = fixture.directory();
        let req_body = json!({
            "mode": "list_contents",
            "params": {
                "target": { "qualified_name": "coord_tools" },
                "recursive": true,
                "include_modules": true,
                "include_tests": true
            }
        });
        let page1 = discover_paged(fixture, req_body.clone(), 0, 10).await;
        assert_eq!(page1["page"]["has_more"], true, "{page1:#}");
        let cursor = page1["page"]["next_cursor"]
            .as_str()
            .expect("page1 next_cursor")
            .to_owned();

        let same = discover_args(
            fixture,
            json!({ "workspace": ws, "cursor": cursor, "limit": 10, "offset": 10, "request": req_body }),
        )
        .await;
        assert!(same.get("error").is_none(), "{same:#}");
        assert_eq!(same["page"]["offset"], 10, "{same:#}");
        assert_eq!(same["page"]["limit"], 10, "{same:#}");

        let other = discover_args(
            fixture,
            json!({ "workspace": ws, "cursor": cursor, "limit": 25, "request": req_body }),
        )
        .await;
        assert_eq!(
            other["error"]["data"]["kind"], "cursor_conflict",
            "{other:#}"
        );
        assert_eq!(other["error"]["data"]["field"], "limit", "{other:#}");
        assert!(
            other["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("keeps limit 10")),
            "{other:#}"
        );
    }
}
