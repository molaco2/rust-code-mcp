use super::*;
use rmc_tools_lifecycle::runtime::CANONICAL_ENVELOPE_VERSION;

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn act_recover_is_registered_with_workspace_only_branch_and_native_dispatch() {
    let target =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/recovery-router-tests");
    std::fs::create_dir_all(&target).unwrap();
    let directory = tempfile::tempdir_in(target).unwrap();
    let workspace = directory.path().join("workspace");
    let artifacts = directory.path().join("artifacts");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&artifacts).unwrap();
    let runtime =
        rmc_runtime::RuntimeState::standalone(rmc_runtime::ArtifactRoot::open(&artifacts).unwrap())
            .unwrap();
    let router = SearchToolRouter::with_runtime_state(runtime);
    let tools = router.tool_router.list_all();
    assert!(
        !tools
            .iter()
            .any(|tool| tool.name.as_ref() == "recover_workspace"),
        "retired recover_workspace must not be registered"
    );
    let tool = tools
        .into_iter()
        .find(|tool| tool.name.as_ref() == "act")
        .expect("act tool is registered");
    let description = tool.description.as_deref().expect("act tool description");
    assert!(
        description.contains("--features rust-edit")
            && description.contains("action: \"recover\"")
            && !description.contains("read_only mode"),
        "act description must document compile-time rust-edit and recover branch: {description}"
    );
    let schema = serde_json::to_value(tool.input_schema).unwrap();
    assert_eq!(schema["type"], "object", "{schema}");
    assert_eq!(schema["additionalProperties"], false, "{schema}");
    assert!(schema.get("oneOf").is_none(), "{schema}");
    assert_eq!(schema["required"], serde_json::json!(["workspace"]));
    assert_eq!(
        schema["properties"]["action"]["enum"],
        serde_json::json!(["apply", "recover"])
    );
    assert!(schema["properties"].get("op").is_some());
    assert!(schema["properties"].get("token").is_some());
    assert!(CANONICAL_AGENT_TOOL_NAMES.contains(&"act"));
    let result = router
        .act(Parameters(
            rmc_tools_lifecycle::edit_params::ActEditParams::recover(
                workspace.display().to_string(),
            ),
        ))
        .await
        .unwrap();
    let result = result_json(&result);
    assert_eq!(result["outcome"], "clean");
    assert_eq!(result["edit_applied"], false);
    assert_eq!(result["graph_refreshed"], false);
    assert!(result.get("policy").is_none());
}

#[tokio::test]
async fn workspace_status_compact_default_omits_inventory_and_fits_budget() {
    let router = test_router();
    let result = router
        .workspace(Parameters(WorkspaceParams(
            rmc_tools_params_request::WorkspaceAction::Status {
                workspace: None,
                view: rmc_tools_params_request::WorkspaceStatusView::Compact,
                embedding_profile: None,
            },
        )))
        .await
        .expect("compact workspace status should succeed");
    let body = first_text(&result);
    let json: serde_json::Value = serde_json::from_str(&body).expect("workspace status JSON");

    assert!(json["sync"].is_object(), "{json}");
    assert!(json["process"].is_object(), "{json}");
    assert!(json["health"].is_object(), "{json}");
    assert!(
        json.get("verification").is_none(),
        "removed readiness remained: {json}"
    );
    assert!(json["tool_surface"].get("agent_tools").is_none(), "{json}");
    assert!(!body.contains("input_schema"), "{body}");
    assert_eq!(json["tool_surface"]["readiness"], "ready");
    let canonical_count = CANONICAL_AGENT_TOOL_NAMES.len();
    let (expected_total, expected_mode) = if cfg!(feature = "rust-edit") {
        (7, "read_write")
    } else {
        (5, "read_only")
    };
    let surface = &json["tool_surface"];
    assert_eq!(surface["registered_count"], canonical_count);
    assert_eq!(surface["expected_count"], canonical_count);
    assert_eq!(surface["canonical_verb_count"], canonical_count);
    assert_eq!(
        surface["canonical_verbs"],
        serde_json::json!(CANONICAL_AGENT_TOOL_NAMES)
    );
    assert_eq!(surface["total_registered_tools"], expected_total);
    assert_eq!(
        surface["registered_tools"].as_array().map(Vec::len),
        Some(expected_total)
    );
    assert_eq!(surface["write_tools_enabled"], cfg!(feature = "rust-edit"));
    assert_eq!(surface["mode"], expected_mode);
    assert_eq!(surface["schema_lookup_tool"], "tool_schema");
    let detail = json["background_sync"]["detail"]
        .as_str()
        .expect("background_sync.detail");
    assert!(
        detail.contains("discover/observe") && detail.contains("workspace(action=\"prepare\")"),
        "{detail}"
    );
    assert_eq!(
        json["metadata"]["canonical_action_surface_version"],
        CANONICAL_ACTION_SURFACE_VERSION
    );
    assert_eq!(
        json["metadata"]["canonical_envelope_version"],
        CANONICAL_ENVELOPE_VERSION
    );
    assert!(
        body.len() <= rmc_tools_lifecycle::runtime::RUNTIME_STATUS_COMPACT_BYTE_BUDGET,
        "compact status was {} bytes",
        body.len()
    );
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn workspace_status_full_reports_authoritative_five_verb_tool_surface() {
    let router = test_router();
    let result = router
        .workspace(Parameters(WorkspaceParams(
            rmc_tools_params_request::WorkspaceAction::Status {
                workspace: None,
                view: rmc_tools_params_request::WorkspaceStatusView::Full,
                embedding_profile: None,
            },
        )))
        .await
        .expect("full workspace status should succeed");
    let body = result
        .content
        .first()
        .and_then(|content| content.as_text())
        .map(|text| text.text.clone())
        .expect("workspace status text");
    let json: serde_json::Value = serde_json::from_str(&body).expect("workspace status JSON");

    assert!(
        json["sync"].is_object(),
        "runtime fields should stay flattened at the top level: {json}"
    );
    assert_eq!(json["tool_surface"]["mode"], "read_write");
    assert_eq!(json["tool_surface"]["write_tools_enabled"], true);
    assert_eq!(json["tool_surface"]["total_registered_tools"], 7);
    let agent_tools = json["tool_surface"]["agent_tools"]
        .as_array()
        .expect("agent tools array");
    let names = agent_tools
        .iter()
        .map(|entry| entry["name"].as_str().expect("tool name"))
        .collect::<Vec<_>>();
    assert_eq!(names, ["observe", "discover", "simulate", "act"]);

    let entry = |name: &str| {
        agent_tools
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("missing {name} entry"))
    };

    for name in ["observe", "discover", "simulate", "act"] {
        let tool = entry(name);
        let registered = router
            .tool_router
            .list_all()
            .into_iter()
            .find(|registered| registered.name.as_ref() == name)
            .unwrap_or_else(|| panic!("missing registered {name}"));
        let expected_schema =
            serde_json::to_value(registered.input_schema.as_ref()).expect("schema serializes");
        assert_eq!(tool["readiness"], "ready");
        assert_eq!(tool["registered"], true);
        assert_eq!(tool["implemented"], true);
        assert!(
            tool["description"]
                .as_str()
                .is_some_and(|description| !description.is_empty()),
            "{tool}"
        );
        assert_eq!(tool["input_schema"], expected_schema, "{name}: {tool}");
    }
}

#[test]
fn workspace_status_invalid_view_is_rejected_at_deserialization() {
    let error = serde_json::from_value::<WorkspaceParams>(serde_json::json!({
        "action": "status",
        "view": "verbose"
    }))
    .expect_err("unknown view must be rejected")
    .to_string();
    assert!(
        error.contains("verbose") && error.contains("compact") && error.contains("full"),
        "{error}"
    );
}

#[tokio::test]
async fn tool_schema_returns_authoritative_canonical_schema_and_versions() {
    let router = test_router();
    // On-point slice 6b (changed on purpose): `tools/list` sends the lean schema; tool_schema
    // sends the full one, of which the listed schema is the lean form.
    let full = crate::router::schema::full_input_schema("discover").expect("full schema");
    let expected_schema = serde_json::to_value(&*full).expect("schema serializes");
    let listed = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "discover")
        .map(|tool| serde_json::to_value(tool.input_schema.as_ref()).expect("schema serializes"))
        .expect("discover registered");
    assert_eq!(
        listed,
        serde_json::to_value(crate::router::schema::lean_input_schema("discover", &full))
            .expect("lean schema")
    );

    let result = router
        .tool_schema(Parameters(ToolSchemaParams {
            name: "discover".to_string(),
        }))
        .await
        .expect("known canonical tool schema");
    let body = result_json(&result);

    assert_eq!(body["schema_version"], TOOL_SCHEMA_RESPONSE_VERSION);
    assert_eq!(
        body["canonical_action_surface_version"],
        CANONICAL_ACTION_SURFACE_VERSION
    );
    assert_eq!(body["name"], "discover");
    assert_eq!(body["surface"], "canonical");
    assert_eq!(body["canonical_name"], "discover");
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
    assert_eq!(body["input_schema"], expected_schema);
    assert!(
        body["description"]
            .as_str()
            .is_some_and(|description| !description.is_empty())
    );
}

#[tokio::test]
async fn every_registered_tool_schema_examples_deserialize_into_live_params() {
    let router = test_router();
    let registered: Vec<String> = router
        .tool_router
        .list_all()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();

    for name in registered {
        let result = router
            .tool_schema(Parameters(ToolSchemaParams { name: name.clone() }))
            .await
            .unwrap_or_else(|error| panic!("{name} schema lookup failed: {error}"));
        let text = first_text(&result);
        assert!(
            text.len() <= rmc_tools_lifecycle::runtime::TOOL_SCHEMA_RESPONSE_BYTE_BUDGET,
            "{name} tool_schema exceeded budget: {} bytes",
            text.len()
        );
        let body = result_json(&result);
        let examples = body["examples"]
            .as_array()
            .unwrap_or_else(|| panic!("{name} examples must be an array: {body}"));
        assert!(
            !examples.is_empty(),
            "{name} must expose runnable tool_schema examples: {body}"
        );

        for example in examples {
            let example = example.clone();
            match name.as_str() {
                "observe" => {
                    serde_json::from_value::<rmc_tools_params_request::ObserveParams>(example)
                        .expect("observe example must deserialize");
                }
                "discover" => {
                    serde_json::from_value::<rmc_tools_params_request::DiscoverParams>(example)
                        .expect("discover example must deserialize");
                }
                "workspace" => {
                    serde_json::from_value::<rmc_tools_params_request::WorkspaceParams>(example)
                        .expect("workspace example must deserialize");
                }
                "build_codemap" => {
                    serde_json::from_value::<rmc_tools_params_request::BuildCodemapParams>(example)
                        .expect("build_codemap example must deserialize");
                }
                "tool_schema" => {
                    serde_json::from_value::<ToolSchemaParams>(example)
                        .expect("tool_schema example must deserialize");
                }
                #[cfg(feature = "rust-edit")]
                "simulate" => {
                    serde_json::from_value::<rmc_tools_lifecycle::edit_params::SimulateEditParams>(
                        example,
                    )
                    .expect("simulate example must deserialize");
                }
                #[cfg(feature = "rust-edit")]
                "act" => {
                    serde_json::from_value::<rmc_tools_lifecycle::edit_params::ActEditParams>(
                        example,
                    )
                    .expect("act example must deserialize");
                }
                other => panic!("unexpected registered tool `{other}`"),
            }
        }
    }
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn tool_schema_rejects_retired_edit_routes_and_aliases() {
    let router = test_router();
    for retired in [
        "check",
        "recover_workspace",
        "simulate_edit",
        "check_edit",
        "act_edit",
    ] {
        let error = router
            .tool_schema(Parameters(ToolSchemaParams {
                name: retired.to_string(),
            }))
            .await
            .expect_err("retired route must not resolve in tool_schema");
        assert_eq!(
            error.code,
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "{retired}: {error}"
        );
    }
}

#[tokio::test]
async fn tool_schema_registered_noncanonical_tool_has_neutral_guidance() {
    let router = test_router();
    let result = router
        .tool_schema(Parameters(ToolSchemaParams {
            name: "build_codemap".to_string(),
        }))
        .await
        .expect("known registered tool schema");
    let body = result_json(&result);

    assert_eq!(body["surface"], "registered");
    assert!(body["canonical_name"].is_null());
    for retired_field in [
        "compatibility",
        "deprecated",
        "canonical_replacement",
        "removal_policy",
        "removal_version",
    ] {
        assert!(
            body.get(retired_field).is_none(),
            "dead alias field `{retired_field}` must be absent: {body}"
        );
    }
    let examples = body["examples"].as_array().expect("build_codemap examples");
    assert_eq!(examples.len(), 2, "{body}");
    for example in examples {
        serde_json::from_value::<rmc_tools_params_request::BuildCodemapParams>(example.clone())
            .expect("build_codemap example must deserialize");
    }
}

#[tokio::test]
async fn tool_schema_workspace_examples_cover_all_seven_actions_and_deserialize() {
    let router = test_router();
    let result = router
        .tool_schema(Parameters(ToolSchemaParams {
            name: "workspace".to_string(),
        }))
        .await
        .expect("workspace tool_schema");
    let text = first_text(&result);
    assert!(
        text.len() <= rmc_tools_lifecycle::runtime::TOOL_SCHEMA_RESPONSE_BYTE_BUDGET,
        "workspace tool_schema exceeded budget: {} bytes",
        text.len()
    );
    let body = result_json(&result);
    let examples = body["examples"]
        .as_array()
        .expect("workspace examples array");
    // On-point slice 2 (changed on purpose): 8 examples, `prepare` twice (plain, and the semantic
    // setup step with `embed_items` and the profile).
    assert_eq!(examples.len(), 8, "{body}");
    let mut actions = Vec::new();
    for example in examples {
        let action = example["action"]
            .as_str()
            .expect("action string")
            .to_string();
        actions.push(action);
        serde_json::from_value::<WorkspaceParams>(example.clone()).unwrap_or_else(|err| {
            panic!("workspace example failed to deserialize: {err}: {example}")
        });
    }
    actions.sort();
    actions.dedup();
    assert_eq!(
        actions,
        [
            "files",
            "instructions",
            "prepare",
            "read",
            "reset",
            "search",
            "status"
        ]
    );
}

#[tokio::test]
async fn every_registered_tool_schema_response_fits_byte_budget() {
    let router = test_router();
    let names = router
        .tool_router
        .list_all()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect::<Vec<_>>();

    for name in names {
        let result = router
            .tool_schema(Parameters(ToolSchemaParams { name: name.clone() }))
            .await
            .unwrap_or_else(|error| panic!("{name} schema lookup failed: {error}"));
        let bytes = first_text(&result).len();
        assert!(
            bytes <= rmc_tools_lifecycle::runtime::TOOL_SCHEMA_RESPONSE_BYTE_BUDGET,
            "{name} tool_schema response is {bytes} bytes; budget is {}",
            rmc_tools_lifecycle::runtime::TOOL_SCHEMA_RESPONSE_BYTE_BUDGET,
        );
    }
}

#[tokio::test]
async fn tool_schema_exposes_slice2_observe_and_discover_extensions() {
    let router = test_router();

    let observe_schema = first_text(
        &router
            .tool_schema(Parameters(ToolSchemaParams {
                name: "observe".to_string(),
            }))
            .await
            .expect("observe tool_schema"),
    );
    for needle in [
        "exports_consumer",
        "exports_kind",
        "caller_crate",
        "references",
        "importers",
        "dependencies",
        "group_by_module",
    ] {
        assert!(
            observe_schema.contains(needle),
            "observe tool_schema missing {needle}"
        );
    }

    let discover_schema = first_text(
        &router
            .tool_schema(Parameters(ToolSchemaParams {
                name: "discover".to_string(),
            }))
            .await
            .expect("discover tool_schema"),
    );
    for needle in [
        "forbidden_dependencies",
        "include_bounded",
        "pub_only",
        "\"rules\"",
    ] {
        assert!(
            discover_schema.contains(needle),
            "discover tool_schema missing {needle}"
        );
    }
}

#[tokio::test]
async fn tool_schema_unknown_name_is_structured_invalid_params() {
    let router = test_router();
    let error = router
        .tool_schema(Parameters(ToolSchemaParams {
            name: "not_a_registered_tool".to_string(),
        }))
        .await
        .expect_err("unknown tool must be rejected");

    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(
        error
            .message
            .as_ref()
            .contains("unknown registered MCP tool")
    );
    let data = error.data.expect("structured unknown-tool data");
    assert_eq!(data["kind"], "unknown_tool");
    assert_eq!(data["requested_name"], "not_a_registered_tool");
    assert_eq!(data["schema_version"], TOOL_SCHEMA_RESPONSE_VERSION);
    assert_eq!(
        data["canonical_action_surface_version"],
        CANONICAL_ACTION_SURFACE_VERSION
    );
}

#[tokio::test]
async fn tool_schema_is_read_only_for_runtime_workspace_state() {
    let temp = tempfile::tempdir().expect("tempdir");
    let router = test_router();
    router.runtime.edit_sessions().mark_pending(temp.path());
    let before = serde_json::to_value(router.runtime.workspace_freshness(temp.path()))
        .expect("freshness serializes");

    router
        .tool_schema(Parameters(ToolSchemaParams {
            name: "observe".to_string(),
        }))
        .await
        .expect("schema lookup succeeds");

    let after = serde_json::to_value(router.runtime.workspace_freshness(temp.path()))
        .expect("freshness serializes");
    assert_eq!(after, before, "schema lookup must not mutate runtime state");
}

#[tokio::test]
async fn workspace_status_router_defaults_enforcement_for_existing_workspace_without_config() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir_all(workspace.join("sub")).unwrap();
    let canonical = std::fs::canonicalize(&workspace)
        .unwrap()
        .display()
        .to_string();

    let router = test_router();
    // Bug #5 check through the router: non-canonical path alias resolves to canonical path.
    let result = router
        .workspace(Parameters(WorkspaceParams(
            rmc_tools_params_request::WorkspaceAction::Status {
                workspace: Some(
                    workspace
                        .join(".")
                        .join("sub")
                        .join("..")
                        .display()
                        .to_string(),
                ),
                view: rmc_tools_params_request::WorkspaceStatusView::Compact,
                embedding_profile: None,
            },
        )))
        .await
        .expect("existing workspace with no config should report defaults");
    let json = result_json(&result);
    assert_eq!(json["workspace"], canonical);
    assert_eq!(json["workspace_freshness"]["workspace"], canonical);

    let enforcement = &json["enforcement"];
    assert_eq!(enforcement["compile_required"], false);
    assert_eq!(enforcement["test_required"], false);
    assert!(enforcement["quality_advisory"]["max_cascade"].is_null());
    assert!(enforcement["quality_advisory"]["max_visibility_deltas"].is_null());
    assert!(enforcement["quality_hard"]["max_cascade"].is_null());
    assert!(enforcement["quality_hard"]["max_complexity_deltas"].is_null());
    assert_eq!(enforcement["allowlist_entry_count"], 0);
}

#[tokio::test]
async fn workspace_status_router_reflects_workspace_enforcement_config() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("ws");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(
        workspace.join("rmc.toml"),
        r#"
[enforcement]
compile_required = true
test_required = true

[[enforcement.allowlist]]
origin = "visibility"
boundary = "crate::legacy"

[enforcement.quality.advisory]
max_call_edge_deltas = 4

[enforcement.quality.hard]
max_complexity_deltas = 1
"#,
    )
    .unwrap();

    let router = test_router();
    let result = router
        .workspace(Parameters(WorkspaceParams(
            rmc_tools_params_request::WorkspaceAction::Status {
                workspace: Some(workspace.display().to_string()),
                view: rmc_tools_params_request::WorkspaceStatusView::Compact,
                embedding_profile: None,
            },
        )))
        .await
        .expect("configured workspace should report policy");
    let json = result_json(&result);
    let enforcement = &json["enforcement"];

    assert_eq!(enforcement["compile_required"], true);
    assert_eq!(enforcement["test_required"], true);
    assert_eq!(enforcement["quality_advisory"]["max_call_edge_deltas"], 4);
    assert_eq!(enforcement["quality_hard"]["max_complexity_deltas"], 1);
    assert_eq!(enforcement["allowlist_entry_count"], 1);
}

#[tokio::test]
async fn workspace_status_router_rejects_nonexistent_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let missing_workspace = temp.path().join("missing-workspace");

    let router = test_router();
    let error = router
        .workspace(Parameters(WorkspaceParams(
            rmc_tools_params_request::WorkspaceAction::Status {
                workspace: Some(missing_workspace.display().to_string()),
                view: rmc_tools_params_request::WorkspaceStatusView::Compact,
                embedding_profile: None,
            },
        )))
        .await
        .expect_err("nonexistent workspace should be rejected");

    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    // The typed rejection surfaces the workspace-fs root error, matching the rmc-runtime
    // and rmc-tools endpoint levels; "workspace root does not exist" only exists in a
    // cfg(test)-only config loader wording.
    assert!(
        error.message.as_ref().contains("root_unavailable"),
        "{}",
        error.message
    );
}
