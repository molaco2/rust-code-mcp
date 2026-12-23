use super::*;
use crate::router::test_support::*;
use rmcp::ServerHandler;

#[tokio::test]
async fn confined_workspace_router_methods_read_known_rust_and_non_rust_paths() {
    let temp = tempfile::tempdir().expect("workspace");
    std::fs::create_dir(temp.path().join("src")).unwrap();
    std::fs::write(temp.path().join("src/lib.rs"), "pub fn value() {}\n").unwrap();
    std::fs::write(temp.path().join("README.md"), "notes\n").unwrap();
    let workspace = temp.path().display().to_string();
    let router = test_router();

    let listed_raw = router
        .workspace(Parameters(WorkspaceParams(
            rmc_tools_params_request::WorkspaceAction::Files {
                workspace: workspace.clone(),
                path: None,
                entry_type: rmc_tools_params_request::WorkspaceEntryType::File,
                extensions: Vec::new(),
                path_contains: None,
                max_depth: None,
                offset: 0,
                limit: 10,
                view: rmc_tools_params_request::WorkspaceStatusView::Compact,
            },
        )))
        .await
        .expect("list through unified workspace router");
    assert_eq!(listed_raw.content.len(), 2);
    let listed = result_json(&listed_raw);
    assert_eq!(listed["total"], 2);
    assert_eq!(listed["paths_block"], 1);
    assert!(listed.get("entries").is_none());
    assert_eq!(
        listed_raw.content[1].as_text().unwrap().text,
        "README.md\nsrc/lib.rs"
    );

    for path in ["src/lib.rs", "README.md"] {
        let read_raw = router
            .workspace(Parameters(
                serde_json::from_value(serde_json::json!({
                    "workspace": workspace.clone(),
                    "action": "read",
                    "path": path,
                    "range": { "mode": "lines", "start_line": 1, "end_line": 1 }
                }))
                .expect("read params"),
            ))
            .await
            .expect("read through unified workspace router");
        let read = result_json(&read_raw);
        assert_eq!(read["path"], path);
        assert_eq!(read["content_block"], 1);
        assert!(read.get("sha256").is_none());
        assert!(
            read_raw.content[1]
                .as_text()
                .unwrap()
                .text
                .contains("\n1: ")
        );
    }
}

#[tokio::test]
async fn workspace_tool_schema_is_registered_bounded_and_exposes_all_seven_actions() {
    let router = test_router();
    let result = router
        .tool_schema(Parameters(ToolSchemaParams {
            name: "workspace".to_string(),
        }))
        .await
        .expect("workspace schema lookup");
    let body = result_json(&result);
    assert_eq!(body["name"], "workspace");
    assert_eq!(body["surface"], "registered");
    for retired_field in [
        "compatibility",
        "deprecated",
        "canonical_replacement",
        "removal_policy",
        "removal_version",
    ] {
        assert!(
            body.get(retired_field).is_none(),
            "dead alias field `{retired_field}` must be absent from tool_schema: {body}"
        );
    }
    let examples = body["examples"].as_array().expect("workspace examples");
    // On-point slice 2 (changed on purpose): `prepare` has two examples, plain and semantic.
    assert_eq!(examples.len(), 8, "{body}");
    let schema = body["input_schema"].to_string();
    for needle in [
        "files",
        "read",
        "search",
        "instructions",
        "status",
        "prepare",
        "reset",
        "target",
        "max_files",
        "max_total_bytes",
        "max_file_bytes",
        "max_depth",
        "limit",
    ] {
        assert!(schema.contains(needle), "schema missing {needle}: {schema}");
    }
    // Flat root object schema (no top-level `oneOf`/`if`/`then`) with `additionalProperties: false`
    // and all 7 action enum values for strict MCP host compatibility.
    assert_eq!(body["input_schema"]["type"], "object");
    assert_eq!(body["input_schema"]["additionalProperties"], false);
    assert!(body["input_schema"].get("oneOf").is_none(), "{body}");
    assert_eq!(
        body["input_schema"]["required"],
        serde_json::json!(["action"])
    );
    let action_enum = body["input_schema"]["properties"]["action"]["enum"]
        .as_array()
        .expect("workspace action enum");
    assert_eq!(action_enum.len(), 7, "{body}");
}

#[tokio::test]
async fn canonical_discover_router_returns_envelope_without_building_a_snapshot() {
    let workspace = tempfile::tempdir().expect("workspace");
    materialize_router_fixture(workspace.path());
    let router = test_unconfigured_router();
    let args = serde_json::json!({
        "workspace": workspace.path().display().to_string(),
        "request": {"mode": "workspace_overview", "params": {}}
    });

    let result = router
        .discover(args.as_object().cloned().expect("object args"))
        .await
        .expect("discover readiness response");
    let envelope = envelope_json(&result);

    // On-point slice 6c (changed on purpose, the lean envelope): `v: 2`, no `request_kind`.
    assert_eq!(envelope["v"], 2, "{envelope}");
    assert!(envelope.get("request_kind").is_none(), "{envelope}");
    assert!(envelope["data"].is_object());
    assert_eq!(result.content.len(), 1);
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn canonical_simulate_read_only_check_returns_canonical_envelope() {
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path();
    let _cleanup = persist_synthetic_router_snapshot(root);
    let router = test_router();
    let directory = root.display().to_string();
    let params = rmc_tools_lifecycle::edit_params::SimulateEditParams::check(
        directory,
        modify_body_op("validation_fixture::alpha", "{\n    7\n}"),
        0,
        20,
    );

    let canonical = router
        .simulate(Parameters(params))
        .await
        .expect("canonical read-only simulate");
    let envelope = envelope_json(&canonical);

    assert_eq!(envelope["request_kind"], "simulate");
    assert_eq!(canonical.content.len(), 1);
    assert!(
        envelope["data"].get("token").is_none(),
        "allow_rebuild=false must not mint a token: {envelope}"
    );
}

#[allow(clippy::await_holding_lock)]
#[cfg(feature = "rust-edit")]
#[tokio::test]
#[ignore = "builds a native graph snapshot and edit session; run explicitly and serially"]
async fn canonical_five_verb_smoke_succeeds_end_to_end() {
    let _serial = ROUTER_E2E_SERIAL.lock().expect("serialize router e2e");
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path();
    materialize_router_fixture(root);
    let _cleanup = clear_router_test_snapshots(root);
    let router = test_router();
    build_router_snapshot(&router, root).await;
    let directory = root.display().to_string();

    let original = std::fs::read(root.join("src/lib.rs")).expect("read original source");
    for (caller, new_callee) in [
        ("validation_fixture::no_call", "validation_fixture::beta"),
        ("validation_fixture::two_calls", "validation_fixture::beta"),
        (
            "validation_fixture::cycle_caller",
            "validation_fixture::cycle_target",
        ),
    ] {
        let refused = router
            .act(Parameters(
                rmc_tools_lifecycle::edit_params::ActEditParams::apply(
                    directory.clone(),
                    redirect_call_op(caller, "validation_fixture::alpha", new_callee),
                    None,
                ),
            ))
            .await
            .expect("structured refusal response");
        let payload = result_json(&refused);
        assert_eq!(payload["outcome"], "refused", "{caller}");
        if caller.ends_with("cycle_caller") {
            assert_eq!(
                payload["refusal"]["requirements"][0]["kind"],
                "cycle_introduced"
            );
        }
        assert_eq!(std::fs::read(root.join("src/lib.rs")).unwrap(), original);
    }

    let discovered = router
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
        .expect("discover");
    let discovered_json = result_json(&discovered);
    assert_eq!(discovered_json["status"], "ok");
    assert_eq!(
        discovered_json["candidates"][0]["qualified_name"],
        "validation_fixture::alpha"
    );
    // A candidate with no `target` is addressed by its `file` and `span`, else by its name.
    let candidate = &discovered_json["candidates"][0];
    let target_json = match candidate.get("target") {
        Some(target) => target.clone(),
        None if candidate["span"].is_array() => serde_json::json!({
            "file": candidate["file"],
            "byte_start": candidate["span"][0],
            "byte_end": candidate["span"][1],
        }),
        None => serde_json::json!({"qualified_name": candidate["qualified_name"]}),
    };
    let target: rmc_tools_params_request::NavigationTargetParams =
        serde_json::from_value(target_json).expect("discover target");

    let observed = router
        .observe_typed(rmc_tools_params_request::ObserveParams {
            workspace: directory.clone(),
            request: rmc_tools_params_request::ObserveRequest::Goto(
                rmc_tools_params_request::GotoParams {
                    target: target.clone(),
                    budget: None,
                    allow_stale_snapshot: None,
                    exports_consumer: None,
                    exports_kind: None,
                    view_options: Default::default(),
                },
            ),
        })
        .await
        .expect("observe");
    let observed_json = result_json(&observed);
    assert_eq!(
        observed_json["focal_node"]["qualified_name"],
        "validation_fixture::alpha"
    );

    let op = redirect_call_op(
        "validation_fixture::caller",
        "validation_fixture::alpha",
        "validation_fixture::beta",
    );
    let simulated = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::edit(
                directory.clone(),
                op.clone(),
            ),
        ))
        .await
        .expect("simulate");
    let simulated_json = result_json(&simulated);
    assert_eq!(simulated_json["gate"]["verdict"], "pass");
    assert_eq!(simulated_json["diff_summary"]["source_edit_count"], 1);
    let token: rmc_runtime::PlanToken =
        serde_json::from_value(simulated_json["token"].clone()).expect("plan token");
    let initial_graph_id = token.graph_id.clone();
    assert_eq!(simulated_json["quality"]["call_edge_delta_count"], 1);
    assert!(
        !router.runtime.edit_sessions().has_pending_edits(root),
        "simulate must not mark the workspace pending"
    );

    let checked = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::check(
                directory.clone(),
                op.clone(),
                0,
                20,
            ),
        ))
        .await
        .expect("read-only simulate check");
    let checked_json = result_json(&checked);
    assert_eq!(checked_json["gate"]["verdict"], "pass");
    assert_eq!(checked_json["diff_summary"]["source_edit_count"], 1);
    assert!(checked_json.get("token").is_none());
    assert!(
        !router.runtime.edit_sessions().has_pending_edits(root),
        "read-only simulate must not mark the workspace pending"
    );

    let acted = router
        .act(Parameters(
            rmc_tools_lifecycle::edit_params::ActEditParams::apply(
                directory.clone(),
                op,
                Some(token),
            ),
        ))
        .await
        .expect("act");
    let acted_env = envelope_json(&acted);
    assert_eq!(acted_env["status"], "applied");
    assert_eq!(acted_env["freshness"]["graph"]["succeeded"], true);
    assert!(acted_env["data"].get("status").is_none(), "{acted_env}");
    assert!(acted_env["data"].get("freshness").is_none(), "{acted_env}");
    assert_eq!(
        router.runtime.read_freshness(root),
        rmc_runtime::ReadFreshness::Fresh
    );
    assert!(
        std::fs::read_to_string(root.join("src/lib.rs"))
            .expect("read lib.rs")
            .contains("self::beta()"),
        "act should render the selected semantic target"
    );

    let refreshed = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::edit(
                directory,
                redirect_call_op(
                    "validation_fixture::caller",
                    "validation_fixture::beta",
                    "validation_fixture::alpha",
                ),
            ),
        ))
        .await
        .expect("simulate against refreshed extracted graph");
    let refreshed_json = result_json(&refreshed);
    let refreshed_token: rmc_runtime::PlanToken =
        serde_json::from_value(refreshed_json["token"].clone()).expect("refreshed token");
    assert_ne!(refreshed_token.graph_id, initial_graph_id);
}

/// Slice 7a: `delete_cascade` moved out of `discover` and into `simulate` (which also owns
/// read-only `allow_rebuild: false` and witnessed `bounded_delete`).
#[cfg(feature = "rust-edit")]
#[test]
fn discover_and_simulate_describe_the_delete_cascade_flow() {
    let router = test_router();
    let tool = |name: &str| {
        router
            .tool_router
            .list_all()
            .into_iter()
            .find(|tool| tool.name.as_ref() == name)
            .unwrap_or_else(|| panic!("missing registered tool {name}"))
    };
    let discover = tool("discover");
    let discover_description = discover.description.as_deref().unwrap_or_default();
    assert!(
        discover_description
            .contains("Auto-prepares missing/stale hypergraph snapshots process-free"),
        "{discover_description}"
    );
    assert!(
        !discover_description.contains("delete_cascade"),
        "discover must no longer advertise moved delete_cascade: {discover_description}"
    );

    let simulate = tool("simulate");
    let description = simulate.description.as_deref().unwrap_or_default();
    for needle in [
        "allow_rebuild: false",
        "delete_cascade",
        "max_nodes <= 256",
        "nothing rebuilt",
        "mint_token: true",
        "never auto-discovers a cascade",
        "`witness` `{graph_id, digest}`",
        "selects exactly root + dependents",
        "exact `bounded_delete` op",
    ] {
        assert!(
            description.contains(needle),
            "simulate description missing {needle}: {description}"
        );
    }
    let schema = serde_json::to_string(&simulate.input_schema).expect("schema serializes");
    for needle in [
        "bounded_delete",
        "delete_cascade",
        "allow_rebuild",
        "mint_token",
        "witness",
        "graph_id",
        "digest",
    ] {
        assert!(
            schema.contains(needle),
            "simulate schema missing {needle}: {schema}"
        );
    }
}

#[cfg(feature = "rust-edit")]
#[test]
fn canonical_act_and_simulate_descriptions_exclude_process_policy() {
    let router = test_router();
    let tools = router.tool_router.list_all();
    for retired in [
        "check",
        "recover_workspace",
        "act_edit",
        "check_edit",
        "simulate_edit",
    ] {
        assert!(
            !tools.iter().any(|tool| tool.name.as_ref() == retired),
            "retired edit tool {retired} must not be registered"
        );
    }
    for name in ["act", "simulate"] {
        let tool = tools
            .iter()
            .find(|tool| tool.name.as_ref() == name)
            .unwrap_or_else(|| panic!("missing registered tool {name}"));
        let description = tool.description.as_deref().unwrap_or_default();
        for removed in [
            "verification",
            "explicit_argv",
            "nix_develop",
            "cargo check",
            "cargo test",
        ] {
            assert!(
                !description.contains(removed),
                "{name} retained {removed}: {description}"
            );
        }
        assert!(description.contains("subprocess"), "{name}: {description}");
    }
}

#[tokio::test]
async fn workspace_instructions_action_is_described_and_supports_root_lookup() {
    let temp = tempfile::tempdir().expect("workspace");
    std::fs::write(temp.path().join("AGENTS.md"), "root instructions\n").unwrap();
    let router = test_router();
    let tool = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "workspace")
        .expect("workspace registered");
    let description = tool.description.as_deref().unwrap_or_default();
    assert!(
        description.contains("root-to-leaf AGENTS.md"),
        "{description}"
    );
    assert!(
        description.contains("Never modifies repository source files"),
        "{description}"
    );
    let schema = serde_json::to_string(&tool.input_schema).expect("schema serializes");
    assert!(schema.contains("workspace"), "{schema}");
    assert!(schema.contains("target_path"), "{schema}");

    let root_lookup_result = router
        .workspace(Parameters(WorkspaceParams(
            rmc_tools_params_request::WorkspaceAction::Instructions {
                workspace: temp.path().display().to_string(),
                target_path: None,
            },
        )))
        .await
        .expect("root instructions through router");
    let root_lookup = result_json(&root_lookup_result);
    assert_eq!(root_lookup["instruction_count"], 1);
    assert_eq!(root_lookup["instructions"][0]["content_block"], 1);
    assert_eq!(
        root_lookup_result.content[1].as_text().unwrap().text,
        "// AGENTS.md\nroot instructions\n"
    );

    let instructions = router.get_info().instructions.unwrap_or_default();
    let normalized_instructions = instructions.to_ascii_lowercase();
    assert!(
        normalized_instructions.contains("must call workspace(action=\"instructions\")"),
        "{instructions}"
    );
    assert!(normalized_instructions.contains("before any mutation or command execution"));
    assert!(
        normalized_instructions.contains("target_path"),
        "server instructions must instruct callers to pass target_path: {instructions}"
    );
    assert!(
        description.contains("else `all` workspaces"),
        "workspace description must document reset scope default: {description}"
    );
    let discover_tool = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "discover")
        .expect("discover registered");
    let discover_desc = discover_tool.description.as_deref().unwrap_or_default();
    // Envelope v2 (on-point slice 6a): the zero is `page.total == 0` (v1 `total_match_count`).
    assert!(
        discover_desc.contains("page.total == 0")
            && discover_desc.contains("an empty page past the end of a list is `answered: true`"),
        "discover description must distinguish zero total matches from empty pages: {discover_desc}"
    );
    assert!(
        discover_desc.contains("single search query"),
        "discover description must clarify OpenRouter query embedding under CachedOnly: {discover_desc}"
    );
}

#[test]
fn observe_schema_exposes_read_view_lenses_and_options() {
    let router = test_router();
    let tool = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "observe")
        .expect("observe registered");
    let listed = serde_json::to_string(&tool.input_schema).expect("schema serializes");
    // On-point slice 6b (changed on purpose): the tuning options are in the full schema that
    // tool_schema sends; `tools/list` sends the lean one.
    let schema = serde_json::to_string(
        &*crate::router::schema::full_input_schema("observe").expect("full schema"),
    )
    .expect("schema serializes");

    for needle in [
        "request",
        "lens",
        "params",
        "goto",
        "zoom",
        "show_body",
        "show_callers",
        "follow_trail",
        "qualified_name",
        "file",
        "byte_start",
        "byte_end",
        "detail",
    ] {
        assert!(
            listed.contains(needle),
            "listed schema missing {needle}: {listed}"
        );
    }
    for needle in [
        "include_target_kinds",
        "known_map_pane_key",
        "neighbor_limit",
        "trail_limit",
        "exports_limit",
        "callsite_limit",
        "body_line_limit",
        "allow_stale_snapshot",
        "\"ids\"",
        "hidden",
        "\"debug\"",
    ] {
        assert!(schema.contains(needle), "schema missing {needle}: {schema}");
    }
    assert!(!schema.contains("read_file_content"), "{schema}");
}

#[test]
fn discover_schema_exposes_canonical_modes_without_chunk_vector_surface() {
    let router = test_router();
    let tool = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "discover")
        .expect("discover registered");
    let schema = serde_json::to_string(&tool.input_schema).expect("schema serializes");

    for needle in [
        "request",
        "mode",
        "params",
        "workspace_overview",
        "lookup",
        "by_content",
        "similar_to",
        "cluster",
        "by_signature",
        "by_attribute",
        "structural",
        "structural_summary",
        "list_contents",
        "include_symbols",
        "limit",
        "offset",
        "summary",
    ] {
        assert!(schema.contains(needle), "schema missing {needle}: {schema}");
    }
    assert!(!schema.contains("delete_cascade"), "{schema}");
    assert!(!schema.contains("vector_chunk"), "{schema}");
    assert!(!schema.contains("LanceDB"), "{schema}");
    assert!(!schema.contains("similarity_space"), "{schema}");
}

/// PR-8: a caller that forgets the `{request:{mode,params}}` wrapper is
/// taught the shape at the router boundary, before endpoint code runs.
#[tokio::test]
async fn discover_tool_teaches_wrapper_on_unwrapped_mode_fields() {
    let router = test_router();
    let args = serde_json::json!({
        "workspace": "/tmp/ws",
        "mode": "lookup",
        "params": { "name": "my_crate::Thing" }
    });
    let error = router
        .discover(args.as_object().cloned().expect("object args"))
        .await
        .expect_err("unwrapped mode fields must be refused");
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    let message = error.message.as_ref();
    assert!(message.contains("missing `request`"), "{message}");
    assert!(
        message.contains("nest the discover selector and its params under `request`"),
        "{message}"
    );
    assert!(message.contains(r#"Example: {"workspace""#), "{message}");
}

/// PR-8: an observe call with no arguments gets the wrapper shape and a
/// overview-preset goto example instead of a bare "missing field" serde error.
#[tokio::test]
async fn observe_tool_teaches_wrapper_on_empty_args() {
    let router = test_router();
    let error = router
        .observe(serde_json::Map::new())
        .await
        .expect_err("empty observe args must be refused");
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    let message = error.message.as_ref();
    assert!(message.contains("missing `request`"), "{message}");
    assert!(
        message.contains(r#"expected {"workspace": "/abs/workspace", "request": {"lens""#),
        "{message}"
    );
    assert!(
        message.contains(r#"Example: {"workspace":"/abs/workspace","request":{"lens":"goto""#),
        "{message}"
    );
    assert!(message.contains(r#""detail":"overview""#), "{message}");
}

// TM-08: the published schema, not just the description, names the four
// codemap renderings so a client can offer them instead of guessing.
#[test]
fn build_codemap_schema_publishes_format_choices() {
    let router = test_router();
    let tool = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "build_codemap")
        .expect("build_codemap registered");
    let schema: serde_json::Value =
        serde_json::to_value(tool.input_schema.as_ref()).expect("schema serializes");
    let format = &schema["properties"]["format"];
    assert!(!format.is_null(), "format property missing: {schema}");

    // Follow the property to wherever the closed value set lives: inline,
    // or behind the `$ref` schemars emits for a named enum.
    let mut choices: Vec<String> = Vec::new();
    let mut collect = |node: &serde_json::Value| {
        if let Some(values) = node["enum"].as_array() {
            choices.extend(values.iter().filter_map(|v| v.as_str().map(str::to_string)));
        }
        if let Some(variants) = node["oneOf"].as_array() {
            choices.extend(
                variants
                    .iter()
                    .filter_map(|variant| variant["const"].as_str().map(str::to_string)),
            );
        }
    };
    collect(format);
    for key in ["anyOf", "allOf", "oneOf"] {
        for branch in format[key].as_array().into_iter().flatten() {
            if let Some(reference) = branch["$ref"].as_str() {
                let name = reference.rsplit('/').next().expect("ref name");
                collect(&schema["definitions"][name]);
                collect(&schema["$defs"][name]);
            }
        }
    }
    choices.sort();
    choices.dedup();
    assert_eq!(
        choices,
        ["all", "json", "mermaid", "outline"],
        "format schema should publish exactly the four renderings: {schema}"
    );
    assert!(
        schema["properties"]["include_tests"]["description"]
            .as_str()
            .is_some_and(|desc| desc.contains("default false")),
        "build_codemap schema must publish include_tests (default false): {schema}"
    );
}

/// TM-01: on a workspace with no published snapshot, every graph-backed read answers with a
/// normal tool result carrying the SAME `status` / `setup_action` / `workspace_root` fields.
/// No valid call fails at transport level solely because the graph is missing, and the
/// canonical verbs hoist that status into the envelope.
#[tokio::test]
async fn missing_graph_state_answers_with_requires_setup_results_not_transport_errors() {
    let workspace = tempfile::tempdir().expect("workspace");
    materialize_router_fixture(workspace.path());
    let router = test_unconfigured_router();
    let directory = workspace.path().display().to_string();

    let discovered = router
        .discover(
            serde_json::json!({
                "workspace": directory.clone(),
                "request": {
                    "mode": "lookup",
                    "params": { "name": "anything::Thing" }
                }
            })
            .as_object()
            .cloned()
            .expect("discover args"),
        )
        .await
        .expect("discover answers a missing snapshot with a result");
    assert_ne!(
        discovered.is_error,
        Some(true),
        "discover setup state is not an error"
    );
    let discovered_env = envelope_json(&discovered);
    // On-point slice 6a: envelope v2 says a setup refusal with the three facts false (v1:
    // `requires_setup`); the diagnostic below names the cause.
    assert_eq!(
        status_facts(&discovered_env),
        (false, false, false),
        "{discovered_env}"
    );
    assert_eq!(
        discovered_env["diagnostics"].as_array().map(Vec::len),
        Some(1),
        "discover reports exactly one cause: {discovered_env}"
    );
    assert_eq!(
        discovered_env["data"]["setup_action"], "capture_unit_inputs",
        "{discovered_env}"
    );
    assert_eq!(
        discovered_env["diagnostics"][0]["kind"], "requires_unit_inputs",
        "{discovered_env}"
    );
    assert_eq!(
        discovered_env["data"]["workspace_root"], directory,
        "{discovered_env}"
    );

    let codemap = router
        .build_codemap(Parameters(
            serde_json::from_value(serde_json::json!({
                "workspace": directory.clone(),
                "task_prompt": "anything",
            }))
            .expect("build_codemap params"),
        ))
        .await
        .expect("build_codemap answers a missing snapshot with a result");
    let observed = router
        .observe_typed(rmc_tools_params_request::ObserveParams {
            workspace: directory.clone(),
            request: rmc_tools_params_request::ObserveRequest::Goto(
                rmc_tools_params_request::GotoParams {
                    target: qualified_target("anything::Thing"),
                    budget: None,
                    allow_stale_snapshot: None,
                    exports_consumer: None,
                    exports_kind: None,
                    view_options: Default::default(),
                },
            ),
        })
        .await
        .expect("observe answers a missing snapshot with a result");
    #[cfg(feature = "rust-edit")]
    let checked = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::check(
                directory.clone(),
                modify_body_op("anything::alpha", "{\n    7\n}"),
                0,
                20,
            ),
        ))
        .await
        .expect("read-only simulate answers a missing snapshot with a result");
    // TM-05: simulate is admitted by the same cheap check, so it joins the family instead of
    // planning the workspace for ~60s and then failing.
    #[cfg(feature = "rust-edit")]
    let simulated = router
        .simulate(Parameters(
            rmc_tools_lifecycle::edit_params::SimulateEditParams::edit(
                directory.clone(),
                modify_body_op("anything::alpha", "{\n    7\n}"),
            ),
        ))
        .await
        .expect("simulate answers a missing snapshot with a result");

    for (tool, result) in [
        ("build_codemap", &codemap),
        ("observe", &observed),
        #[cfg(feature = "rust-edit")]
        ("simulate(allow_rebuild=false)", &checked),
        #[cfg(feature = "rust-edit")]
        ("simulate(allow_rebuild=true)", &simulated),
    ] {
        assert_ne!(
            result.is_error,
            Some(true),
            "{tool} setup state is not an error"
        );
        let body = result_json(result);
        assert_eq!(
            body["setup_action"], "capture_unit_inputs",
            "{tool}: {body}"
        );
        assert_eq!(body["workspace_root"], directory, "{tool}: {body}");
        // Diagnostics and status live in exactly one slot: top-level payload for standalone/raw
        // results, hoisted envelope slot (removed from `data`) for canonical verbs (TM-04 / 7b).
        let wire: serde_json::Value = serde_json::from_str(&first_text(result)).expect("wire JSON");
        // Track 4: `observe` emits finalized envelope v2 directly with the three status facts,
        // while `build_codemap` and `simulate` keep v1 `"requires_setup"`.
        if tool == "observe" {
            assert_eq!(wire["v"], 2, "{tool}: {wire}");
            assert_eq!(
                wire["status"],
                serde_json::json!({"answered": false, "complete": false, "exhaustive": false}),
                "{tool}: {wire}"
            );
        } else {
            assert_eq!(wire["status"], "requires_setup", "{tool}: {wire}");
            if tool == "build_codemap" {
                assert_eq!(
                    wire["token_cost"].as_u64(),
                    Some(first_text(result).len().div_ceil(4) as u64),
                    "build_codemap refusal must include exact token_cost: {wire}"
                );
            }
        }
        assert_eq!(
            wire["diagnostics"].as_array().map(Vec::len),
            Some(1),
            "{tool} reports exactly one cause: {wire}"
        );
        assert_eq!(
            wire["diagnostics"][0]["kind"], "requires_unit_inputs",
            "{tool}: {wire}"
        );
    }
    // Canonical `simulate` symmetrically hoists `status` out of `data` without duplication.
    #[cfg(feature = "rust-edit")]
    {
        for env in [envelope_json(&checked), envelope_json(&simulated)] {
            assert_eq!(env["status"], "requires_setup", "{env}");
            assert!(env["data"].get("status").is_none(), "{env}");
            assert!(env["data"].get("diagnostics").is_none(), "{env}");
        }
    }
}

/// End-to-end tests of the two read tools on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`): what a tool description promises, and the
/// same declaration through both tools.
mod on_point {
    use crate::router::test_support::{
        on_point_call, on_point_router, on_point_tool_description, result_json,
    };
    use rmc_tools_params_request::WorkspaceParams;
    use rmcp::handler::server::wrapper::Parameters;
    use serde_json::{Value, json};

    /// The `data` of a canonical envelope.
    fn data(envelope: &Value) -> &Value {
        &envelope["data"]
    }

    #[tokio::test]
    async fn defect_10_i_10_include_coverage_gives_what_the_description_promises() {
        let description = on_point_tool_description(&on_point_router(), "observe");
        let envelope = on_point_call(
            "observe",
            json!({ "lens": "goto", "params": {
                "qualified_name": "config::paths::data_dir", "include_coverage": true
            } }),
        )
        .await;
        assert!(envelope["error"].is_null(), "{envelope:#}");
        // A read that omitted parts for its read limit says `truncated`.
        fn omissions_are_truncations(value: &Value) {
            match value {
                Value::Object(map) => {
                    if map
                        .get("omitted")
                        .is_some_and(|omitted| omitted["reason"] == "read_limit")
                    {
                        assert_eq!(map.get("truncated"), Some(&Value::Bool(true)), "{value:#}");
                    }
                    map.values().for_each(omissions_are_truncations);
                }
                Value::Array(items) => items.iter().for_each(omissions_are_truncations),
                _ => {}
            }
        }
        omissions_are_truncations(&envelope);
        if description.contains("input_scopes") {
            assert!(
                envelope.to_string().contains("\"input_scopes\""),
                "the observe description promises decoded `input_scopes` with include_coverage: {:#}",
                data(&envelope)["focal_node"]
            );
        }
    }

    /// The location objects of `value`: every object with a workspace `file` and a byte span,
    /// as `{file, byte_start, byte_end}` and the lines it has. A request (`fix`, `next_step`) is
    /// no location.
    fn locations(value: &Value, out: &mut Vec<Value>) {
        match value {
            Value::Object(map) => {
                let file = map.get("file").and_then(Value::as_str);
                if let (Some(file), Some(_), Some(_)) = (
                    file,
                    map.get("byte_start").and_then(Value::as_u64),
                    map.get("byte_end").and_then(Value::as_u64),
                ) && !file.starts_with("__rmc_expansion")
                {
                    let mut location = serde_json::Map::new();
                    for key in ["file", "line_start", "line_end", "byte_start", "byte_end"] {
                        if let Some(member) = map.get(key) {
                            location.insert(key.to_owned(), member.clone());
                        }
                    }
                    out.push(Value::Object(location));
                }
                for (key, member) in map {
                    if !matches!(key.as_str(), "fix" | "next_step" | "setup_action") {
                        locations(member, out);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| locations(item, out)),
            _ => {}
        }
    }

    /// Exit criterion of proposal section 12 (on-point slice 6a): a span of any response, sent
    /// back as it is (its `file`, `line_start`, `line_end`, `byte_start`, `byte_end`), is an
    /// observe target that lands where it points.
    #[tokio::test]
    async fn exit_a_location_of_any_response_is_a_target_as_it_is() {
        let requests = [
            (
                "discover",
                json!({ "mode": "lookup", "params": { "name": "config::paths::data_dir" } }),
            ),
            (
                "discover",
                json!({ "mode": "by_signature", "params": { "scope": { "crate_name": "config" } } }),
            ),
            (
                "discover",
                json!({ "mode": "list_contents", "params": { "target": { "qualified_name": "config::paths" } } }),
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "qualified_name": "config::paths::data_dir" } }),
            ),
            (
                "observe",
                json!({ "lens": "show_callers", "params": { "qualified_name": "config::paths::data_dir" } }),
            ),
            (
                "observe",
                json!({ "lens": "follow_trail", "params": {
                "qualified_name": "store::record::TranscriptRecord",
                "steps": [{ "step": "follow_trail", "kind": "references" }],
            } }),
            ),
            (
                "observe",
                json!({ "lens": "show_body", "params": { "qualified_name": "config::paths::data_dir" } }),
            ),
        ];
        let mut all = Vec::new();
        for (tool, request) in requests {
            let envelope = on_point_call(tool, request.clone()).await;
            assert!(envelope["error"].is_null(), "{request}: {envelope:#}");
            let mut found = Vec::new();
            locations(&envelope, &mut found);
            // On-point slice 6c (changed on purpose, "byte spans only on node rows"): a request
            // gives a location with a byte span (a node row) or one with lines only (the
            // `show_body` block); `exit_a_line_only_location_is_a_target_in_every_lens` sends
            // the line-only ones back.
            let mut line_only = Vec::new();
            line_locations(&envelope, &mut line_only);
            assert!(
                !found.is_empty() || !line_only.is_empty(),
                "{request} gives a location: {envelope:#}"
            );
            all.extend(found);
        }
        all.sort_by_key(|location| location.to_string());
        all.dedup();
        // On-point slice 6b (changed on purpose; proposal 12, lean rows: "call site"): a call or
        // reference site gives its file and its line, not a byte span, so the locations left are
        // those of the nodes (rows, focal nodes, bodies): 6 distinct ones on the fixture.
        assert!(all.len() >= 5, "{all:#?}");
        for location in &all {
            let landed =
                on_point_call("observe", json!({ "lens": "goto", "params": location })).await;
            assert!(
                landed["error"].is_null(),
                "the location {location} is a target as it is: {landed:#}"
            );
            let file = location["file"].as_str().unwrap_or_default();
            assert!(landed.to_string().contains(file), "{location}: {landed:#}");
            // A node that the target lands on holds the span.
            let node = &landed["data"]["focal_node"];
            if let (Some(start), Some(end)) =
                (node["byte_start"].as_u64(), node["byte_end"].as_u64())
                && node["file"] == location["file"]
            {
                assert!(
                    start <= location["byte_start"].as_u64().unwrap_or(0)
                        && location["byte_end"].as_u64().unwrap_or(0) <= end,
                    "{location} lands in {node:#}"
                );
            }
        }
        // The lines alone are a target too, and lines that are not the span's are refused.
        let with_lines = all
            .iter()
            .find(|location| location["line_start"].as_u64().is_some_and(|line| line > 1))
            .cloned()
            .expect("a location with lines");
        let lines = on_point_call(
            "observe",
            json!({ "lens": "goto", "params": {
                "file": with_lines["file"],
                "line_start": with_lines["line_start"],
                "line_end": with_lines["line_end"],
            } }),
        )
        .await;
        assert!(lines["error"].is_null(), "{with_lines}: {lines:#}");
        let mut wrong = with_lines;
        wrong["line_start"] = json!(1);
        let refused = on_point_call("observe", json!({ "lens": "goto", "params": wrong })).await;
        assert_eq!(
            refused["error"]["data"]["field"], "request.params.line_start",
            "{refused:#}"
        );
    }

    /// The line-only locations of `value` (on-point slice 6c, "byte spans only on node rows"):
    /// every object with a workspace `file` and its `line_start` but no byte span (a call row, a
    /// trail site, a gap, a module's `declared_at`, a `show_body` block), as its `file`,
    /// `line_start` and `line_end`, with the caller that a call row names. A request (`fix`,
    /// `next_step`) is no location.
    fn line_locations(value: &Value, out: &mut Vec<(Value, Option<String>)>) {
        match value {
            Value::Object(map) => {
                let file = map.get("file").and_then(Value::as_str);
                if let (Some(file), Some(_)) = (file, map.get("line_start").and_then(Value::as_u64))
                    && !map.contains_key("byte_start")
                    && !file.starts_with("__rmc_expansion")
                {
                    let mut location = serde_json::Map::new();
                    for key in ["file", "line_start", "line_end"] {
                        if let Some(member) = map.get(key) {
                            location.insert(key.to_owned(), member.clone());
                        }
                    }
                    let caller = map
                        .get("caller")
                        .and_then(|caller| caller["qualified_name"].as_str())
                        .map(str::to_owned);
                    out.push((Value::Object(location), caller));
                }
                for (key, member) in map {
                    if !matches!(key.as_str(), "fix" | "next_step" | "setup_action") {
                        line_locations(member, out);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| line_locations(item, out)),
            _ => {}
        }
    }

    /// Whether `params` with the target `location` merged in is answered by `lens`.
    async fn lands(tool: &str, lens: &str, params: Value, location: &Value) -> Value {
        let mut params = params;
        for (key, member) in location.as_object().into_iter().flatten() {
            params[key] = member.clone();
        }
        let selector = if tool == "discover" { "mode" } else { "lens" };
        on_point_call(tool, json!({ selector: lens, "params": params })).await
    }

    /// Exit criterion of proposal section 12 for the locations with no byte span (on-point slice
    /// 6c, "byte spans only on node rows"; slice 6b gave call and trail sites their line only):
    /// each one, sent back as it is, is a target. Every one lands with `goto`, a call row on its
    /// caller; one of each request is a target of every observe lens (`goto`, `zoom`,
    /// `show_body`, `show_callers`, `follow_trail`, a `goto` step), of `discover` `list_contents`
    /// (`target`) and of `similar_to` (`anchor`).
    #[tokio::test]
    async fn exit_a_line_only_location_is_a_target_in_every_lens() {
        let data_dir = "config::paths::data_dir";
        let requests = [
            // Call rows and the gaps of the call coverage.
            json!({ "lens": "show_callers", "params": { "qualified_name": data_dir } }),
            // Reference sites of a trail.
            json!({ "lens": "follow_trail", "params": {
                "qualified_name": "store::record::TranscriptRecord",
                "steps": [{ "step": "follow_trail", "kind": "references" }],
            } }),
            // The body block.
            json!({ "lens": "show_body", "params": { "qualified_name": data_dir } }),
            // The `mod` line of an out-of-line module.
            json!({ "lens": "goto", "params": { "qualified_name": "config::paths" } }),
        ];
        let mut samples = Vec::new();
        let mut all = Vec::new();
        for request in requests {
            let envelope = on_point_call("observe", request.clone()).await;
            assert!(envelope["error"].is_null(), "{request}: {envelope:#}");
            let mut found = Vec::new();
            line_locations(&envelope, &mut found);
            assert!(
                !found.is_empty(),
                "{request} gives a line-only location: {envelope:#}"
            );
            samples.push(found[0].0.clone());
            all.extend(found);
        }
        all.sort_by_key(|(location, caller)| format!("{location}{caller:?}"));
        all.dedup();
        for (location, caller) in &all {
            let landed = lands("observe", "goto", json!({}), location).await;
            assert!(
                landed["error"].is_null(),
                "{location} is a target as it is: {landed:#}"
            );
            let file = location["file"].as_str().unwrap_or_default();
            assert!(landed.to_string().contains(file), "{location}: {landed:#}");
            // A call row lands on its caller: the innermost item of the call's line.
            if let Some(caller) = caller {
                assert_eq!(
                    landed["data"]["focal_node"]["qualified_name"], *caller,
                    "{location} lands on its caller: {landed:#}"
                );
            }
        }
        // One location of each kind, in every lens and in both discover targets. A location that
        // lands on an item is answered by each; one that lands on another view (a `mod` line
        // lands on the file view of its file) may be refused by a lens or a move that does not
        // fit that view (`zoom out` of a file, `show_callers` of a module), but never for its
        // target fields.
        let profile = "openrouter-voyage-code-4";
        let names_the_target = |answer: &Value| {
            answer["error"]["data"]["kind"] != "wrong_node_kind"
                && answer["error"]["data"]["field"]
                    .as_str()
                    .is_some_and(|field| {
                        [
                            "file",
                            "line_start",
                            "line_end",
                            "byte_start",
                            "byte_end",
                            "anchor",
                            "target",
                        ]
                        .iter()
                        .any(|name| field.ends_with(name))
                    })
        };
        for location in &samples {
            let landed = lands("observe", "goto", json!({}), location).await;
            let on_item = landed["data"]["focal_node"]["item_kind"].is_string();
            let lenses = [
                ("observe", "zoom", json!({ "direction": "out" })),
                ("observe", "show_body", json!({})),
                ("observe", "show_callers", json!({})),
                (
                    "observe",
                    "follow_trail",
                    json!({ "steps": [{ "step": "follow_trail", "kind": "references" }] }),
                ),
                ("discover", "list_contents", json!({})),
                (
                    "discover",
                    "similar_to",
                    json!({ "estimate_only": true, "embedding_profile": profile }),
                ),
            ];
            for (tool, lens, params) in lenses {
                let answer = match lens {
                    "list_contents" => {
                        on_point_call(
                            tool,
                            json!({ "mode": lens, "params": { "target": location } }),
                        )
                        .await
                    }
                    "similar_to" => {
                        let mut params = params;
                        params["anchor"] = location.clone();
                        on_point_call(tool, json!({ "mode": lens, "params": params })).await
                    }
                    _ => lands(tool, lens, params, location).await,
                };
                if on_item {
                    assert!(
                        answer["error"].is_null(),
                        "{tool} {lens} takes {location}: {answer:#}"
                    );
                } else {
                    assert!(
                        !names_the_target(&answer),
                        "{tool} {lens} takes {location}: {answer:#}"
                    );
                }
            }
            // A `goto` step of a trail takes it too.
            let mut step = json!({ "step": "goto" });
            for (key, member) in location.as_object().into_iter().flatten() {
                step[key] = member.clone();
            }
            let stepped = on_point_call(
                "observe",
                json!({ "lens": "follow_trail", "params": { "qualified_name": data_dir, "steps": [step] } }),
            )
            .await;
            assert!(
                stepped["error"].is_null(),
                "a goto step takes {location}: {stepped:#}"
            );
        }
    }

    /// Defect `6c-1` (Issue 21): the `declared_at` of an out-of-line module, its `mod` line, is
    /// a location of a response and a valid `discover(list_contents)` target, resolving to the
    /// module that the line declares.
    #[tokio::test]
    async fn defect_6c_1_a_mod_line_is_a_discover_target() {
        let module = on_point_call(
            "observe",
            json!({ "lens": "goto", "params": { "qualified_name": "config::paths" } }),
        )
        .await;
        let declared_at = module["data"]["focal_node"]["declared_at"].clone();
        assert!(declared_at["line_start"].is_u64(), "{module:#}");
        let listed = on_point_call(
            "discover",
            json!({ "mode": "list_contents", "params": { "target": declared_at } }),
        )
        .await;
        assert!(
            listed["error"].is_null(),
            "{declared_at} is a target: {listed:#}"
        );
        let rows = listed["data"]["candidates"].to_string();
        assert!(
            rows.contains("config::paths::data_dir"),
            "it lists config::paths: {listed:#}"
        );
    }

    /// Exit criterion of proposal section 12 (on-point slice 6a): every error of both tools carries
    /// a kind and a field path, in one wording per mistake, with no internal prefix.
    #[tokio::test]
    async fn exit_every_error_has_a_kind_and_a_field_path() {
        let cases = [
            (
                "discover",
                json!({ "mode": "bogus", "params": {} }),
                "request.mode",
            ),
            (
                "discover",
                json!({ "mode": "lookup", "params": { "name": "x", "kind": "widget" } }),
                "request.params.kind",
            ),
            (
                "discover",
                json!({ "mode": "similar_to", "params": { "anchor": { "qualified_name": "a", "node_id": "abcdef01" } } }),
                "request.params.anchor.node_id",
            ),
            (
                "discover",
                json!({ "mode": "similar_to", "params": { "anchor": { "file": "crates/config/src/paths.rs", "byte_start": 1 } } }),
                "request.params.anchor.byte_end",
            ),
            (
                "discover",
                json!({ "mode": "similar_to", "params": { "anchor": { "qualified_name": "config::paths::data_dirr" } } }),
                "request.params.anchor.qualified_name",
            ),
            (
                "discover",
                json!({ "mode": "by_signature", "params": { "scope": {} } }),
                "request.params.scope.crate_name",
            ),
            (
                "discover",
                json!({ "mode": "structural", "params": { "role": "mut_static", "max_cycle_length": 3 } }),
                "request.params.max_cycle_length",
            ),
            (
                "discover",
                json!({ "mode": "structural", "params": { "role": "function_body_pattern", "patterns": ["unwrap()"] } }),
                "request.params.patterns[0]",
            ),
            (
                "discover",
                json!({ "mode": "structural_summary", "params": { "role": "name_collisions", "source_scope": "foo" } }),
                "request.params.source_scope",
            ),
            (
                "discover",
                json!({ "mode": "cluster", "params": { "substrate": "items", "purpose": "foo" } }),
                "request.params.purpose",
            ),
            (
                "discover",
                json!({ "mode": "list_contents", "params": {} }),
                "request.params.target",
            ),
            (
                "observe",
                json!({ "lens": "peek", "params": {} }),
                "request.lens",
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": {} }),
                "request.params.qualified_name",
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "qualified_name": "a", "file": "b" } }),
                "request.params.qualified_name",
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "qualified_name": "no_such::thing" } }),
                "request.params.qualified_name",
            ),
            (
                "observe",
                json!({ "lens": "zoom", "params": { "qualified_name": "config", "direction": "up" } }),
                "request.params.direction",
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "qualified_name": "config", "include_target_kinds": ["library"] } }),
                "request.params.include_target_kinds",
            ),
            (
                "observe",
                json!({ "lens": "follow_trail", "params": { "qualified_name": "config", "steps": [{ "step": "show_callers" }] } }),
                "request.params.steps[0].depth",
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "file": "crates/config/src/paths.rs", "byte_start": 50, "byte_end": 10 } }),
                "request.params.byte_start",
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "file": "crates/config/src/paths.rs", "line_start": 1, "line_end": 99999 } }),
                "request.params.line_start",
            ),
            (
                "observe",
                json!({ "lens": "show_body", "params": { "qualified_name": "config::paths::data_dir", "line_limit": 0 } }),
                "request.params.line_limit",
            ),
        ];
        for (tool, request, field) in cases {
            let answer = on_point_call(tool, request.clone()).await;
            let error = &answer["error"];
            assert!(!error.is_null(), "{tool} {request} is refused: {answer:#}");
            let data = &error["data"];
            assert!(
                data["kind"].as_str().is_some_and(|kind| !kind.is_empty()),
                "{request}: {error:#}"
            );
            assert_eq!(data["field"], field, "{request}: {error:#}");
            let message = error["message"].as_str().unwrap_or_default();
            assert!(!message.starts_with("navigation failed"), "{message}");
            // A fix is offered only when it parses (the router checks it).
            if let Some(fix) = data.get("fix") {
                assert!(fix["arguments"].is_object(), "{error:#}");
            }
        }
    }

    /// The v2 wire has none of the v1 names (on-point slice 6a), in the responses of both tools.
    #[tokio::test]
    async fn the_v2_wire_has_no_v1_field() {
        const V1_KEYS: &[&str] = &[
            "span",
            "snapshot_span",
            "label",
            "list_meta",
            "pagination",
            "caller_qualified_name",
            "callee_qualified_name",
            "fn_qualified_name",
            "target_qualified",
            "module_qualified",
            "call_site",
            "reference_site",
            "callers_total",
            "callees_total",
            "candidates_total",
            "exports_omitted",
            "suggested_request",
            "consumer_crate",
            "producer_crate",
            "returned_line_count",
            "total_line_count",
            "body_bytes",
        ];
        fn check(value: &Value, path: &str) {
            match value {
                Value::Object(map) => {
                    for (key, member) in map {
                        if matches!(
                            key.as_str(),
                            "fix" | "next_step" | "setup_action" | "input_scopes"
                        ) {
                            continue;
                        }
                        assert!(!V1_KEYS.contains(&key.as_str()), "{path}/{key}");
                        assert!(!key.ends_with("_truncated"), "{path}/{key}");
                        if matches!(
                            key.as_str(),
                            "kind"
                                | "node_kind"
                                | "item_kind"
                                | "binding_kind"
                                | "relation"
                                | "scale"
                                | "category"
                                | "namespace"
                        ) && let Some(text) = member.as_str()
                        {
                            assert!(
                                !text.chars().any(|ch| ch.is_ascii_uppercase()),
                                "{path}/{key} = {text}"
                            );
                        }
                        check(member, &format!("{path}/{key}"));
                    }
                }
                Value::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        check(item, &format!("{path}/{index}"));
                    }
                }
                _ => {}
            }
        }
        let requests = [
            (
                "discover",
                json!({ "mode": "lookup", "params": { "name": "config::paths::data_dir" } }),
            ),
            (
                "discover",
                json!({ "mode": "workspace_overview", "params": {} }),
            ),
            (
                "discover",
                json!({ "mode": "structural_summary", "params": { "role": "crate_edges", "include_symbols": true } }),
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "qualified_name": "config::paths" } }),
            ),
            (
                "observe",
                json!({ "lens": "goto", "params": { "qualified_name": "config::paths::data_dir", "include_coverage": true } }),
            ),
            (
                "observe",
                json!({ "lens": "show_callers", "params": { "qualified_name": "config::paths::data_dir", "depth": 2, "include_call_trees": true } }),
            ),
            (
                "observe",
                json!({ "lens": "follow_trail", "params": {
                "qualified_name": "store::record::TranscriptRecord",
                "steps": [{ "step": "follow_trail", "kind": "importers" }, { "step": "follow_trail", "kind": "references" }],
            } }),
            ),
            (
                "observe",
                json!({ "lens": "show_body", "params": { "qualified_name": "config::paths::data_dir", "line_limit": 2 } }),
            ),
            (
                "observe",
                json!({ "lens": "zoom", "params": { "qualified_name": "config::paths", "direction": "in" } }),
            ),
        ];
        for (tool, request) in requests {
            let envelope = on_point_call(tool, request.clone()).await;
            assert!(envelope["error"].is_null(), "{request}: {envelope:#}");
            // On-point slice 6c (changed on purpose, the lean envelope): the version is `v: 2`;
            // the tool, the mode and a page's defaults (`offset: 0`, `list: candidates`) are not
            // echoed.
            assert_eq!(envelope["v"], 2, "{request}");
            for echo in ["schema_version", "request_kind"] {
                assert!(envelope.get(echo).is_none(), "{request}: {echo}");
            }
            assert!(
                envelope["data"].get("mode").is_none(),
                "{request}: {envelope:#}"
            );
            if let Some(page) = envelope.get("page") {
                assert_ne!(page.get("offset"), Some(&json!(0)), "{request}: {page}");
                assert_ne!(
                    page.get("list"),
                    Some(&json!("candidates")),
                    "{request}: {page}"
                );
            }
            assert!(envelope["status"].is_object(), "{request}: {envelope:#}");
            check(&envelope, "");
        }
    }

    #[tokio::test]
    async fn defect_15_i_5_both_tools_render_one_declaration_the_same_way() {
        let name = "coord_tools::tool::Tool::execute";
        let discovered = on_point_call(
            "discover",
            json!({
                "mode": "lookup", "params": { "name": name }
            }),
        )
        .await;
        let row = &data(&discovered)["candidates"][0];
        assert_eq!(row["qualified_name"], name, "{discovered:#}");
        // The row's signature, or the declaration line that ends its preview.
        let discover_text = row["signature"]
            .as_str()
            .or_else(|| {
                row["preview"]
                    .as_str()
                    .and_then(|preview| preview.lines().last())
            })
            .unwrap_or_default()
            .trim()
            .trim_end_matches(';')
            .to_owned();
        let observed = on_point_call(
            "observe",
            json!({
                "lens": "goto", "params": { "qualified_name": name }
            }),
        )
        .await;
        let observe_text = data(&observed)["focal_node"]["signature"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        assert!(!discover_text.is_empty(), "{discovered:#}");
        assert_eq!(discover_text, observe_text, "discover against observe");
    }

    #[tokio::test]
    async fn v6_slice_3_list_contents_outline_returns_two_blocks_and_converged_token_cost() {
        let fixture = rmc_tools_test_support::on_point_fixture::on_point();
        let router = on_point_router();
        let args = json!({
            "workspace": fixture.directory(),
            "request": {
                "mode": "list_contents",
                "params": {
                    "target": { "qualified_name": "config" },
                    "format": "outline",
                    "recursive": true,
                }
            }
        })
        .as_object()
        .cloned()
        .expect("object args");
        let result = router.discover(args).await.expect("discover outline");
        assert_eq!(result.content.len(), 2, "expected 2 content blocks");
        let block0 = result.content[0]
            .as_text()
            .expect("json block")
            .text
            .as_str();
        let block1 = result.content[1]
            .as_text()
            .expect("outline block")
            .text
            .as_str();
        let envelope: Value = serde_json::from_str(block0).expect("envelope json");

        assert_eq!(envelope["v"], 2);
        assert_eq!(
            envelope["status"],
            json!({ "answered": true, "complete": true, "exhaustive": true }),
            "{envelope:#}"
        );
        assert_eq!(envelope["data"]["outline_block"], 1, "{envelope:#}");
        assert!(envelope["data"].get("outline").is_none(), "{envelope:#}");
        assert_eq!(envelope["data"]["candidates"], json!([]), "{envelope:#}");
        let meta = &envelope["data"]["summary"]["mode_metadata"];
        assert_eq!(meta["format"], "outline", "{meta:#}");
        assert!(
            meta["files_included"].as_u64().unwrap_or(0) >= 1,
            "{meta:#}"
        );
        assert_eq!(meta["files_included"], meta["files_total"], "{meta:#}");
        assert_eq!(meta["truncated"], false, "{meta:#}");
        assert_eq!(meta["parse_fallbacks"], json!([]), "{meta:#}");
        assert!(
            block1.starts_with("// === ")
                && block1.contains("data_dir")
                && block1.contains("{ ... }"),
            "unexpected outline text:\n{block1}"
        );
        let expected_cost = (block0.len() + block1.len()).div_ceil(4) as u64;
        assert_eq!(
            envelope["data"]["token_cost"].as_u64(),
            Some(expected_cost),
            "token_cost must converge across both content blocks"
        );
    }

    #[tokio::test]
    async fn v6_slice_4_compact_workspace_files_and_read_reduce_tokens_and_keep_full_opt_in() {
        let ws = rmc_tools_test_support::on_point_fixture::on_point().directory();
        let router = on_point_router();
        let call = |payload: Value| async {
            let params: WorkspaceParams = serde_json::from_value(payload).expect("params");
            router
                .workspace(Parameters(params))
                .await
                .expect("workspace")
        };
        let tokens = |res: &rmcp::model::CallToolResult| {
            result_json(res)["token_cost"].as_u64().expect("token_cost")
        };

        let files_c = call(json!({"workspace": ws, "action": "files", "limit": 100})).await;
        let files_f =
            call(json!({"workspace": ws, "action": "files", "limit": 100, "view": "full"})).await;
        let read_c = call(json!({
            "workspace": ws,
            "action": "read",
            "path": "crates/config/src/paths.rs",
            "range": {"mode": "lines", "start_line": 1, "end_line": 10},
        }))
        .await;
        let read_f = call(json!({
            "workspace": ws,
            "action": "read",
            "path": "crates/config/src/paths.rs",
            "range": {"mode": "lines", "start_line": 1, "end_line": 10},
            "view": "full",
        }))
        .await;
        assert_eq!((files_c.content.len(), files_f.content.len()), (2, 1));
        assert_eq!(
            read_c.content[1].as_text().unwrap().text,
            read_f.content[1].as_text().unwrap().text
        );
        let (fc_tok, ff_tok) = (tokens(&files_c), tokens(&files_f));
        let (rc_tok, rf_tok) = (tokens(&read_c), tokens(&read_f));
        assert!(fc_tok < ff_tok && rc_tok < rf_tok);
        eprintln!(
            "v6 slice 4 measured tokens: files compact={fc_tok} vs full={ff_tok}; \
             read(1..=10) compact={rc_tok} vs full={rf_tok}"
        );
    }
}

#[path = "router_agent_surface_freshness_tests.rs"]
mod freshness;
#[path = "router_agent_surface_runtime_tests.rs"]
mod runtime;
