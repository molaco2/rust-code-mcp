use super::test_support::*;
use super::*;

const REGISTERED_TOOL_INVENTORY: &[&str] = &[
    #[cfg(feature = "rust-edit")]
    "act",
    "build_codemap",
    "discover",
    "observe",
    #[cfg(feature = "rust-edit")]
    "simulate",
    "tool_schema",
    "workspace",
];

/// All 5 edit/recovery/alias routes retired or merged into `simulate` + `act`
/// in Slice 7a.
const RETIRED_EDIT_TOOL_INVENTORY: &[&str] = &[
    "act_edit",
    "check",
    "check_edit",
    "recover_workspace",
    "simulate_edit",
];

/// All 10 non-source-mutating workspace/lifecycle/status tools collapsed into
/// unified `workspace(action)` in Slice 6a.
const RETIRED_WORKSPACE_TOOL_INVENTORY: &[&str] = &[
    "build_hypergraph",
    "clear_runtime",
    "enforcement_report",
    "health_check",
    "index_codebase",
    "runtime_status",
    "workspace_files",
    "workspace_instructions",
    "workspace_read",
    "workspace_search",
];

/// All 40 legacy granular tools retired in Slice 3 once witnessed by canonical
/// `observe` and `discover`.
const RETIRED_LEGACY_TOOL_INVENTORY: &[&str] = &[
    "call_graph",
    "callers_in_crate",
    "calls_from",
    "channel_capacity_audit",
    "crate_dependency_metric",
    "crate_edges",
    "crate_types",
    "dead_pub_in_crate",
    "dead_pub_report",
    "derive_audit",
    "enum_variants",
    "fn_body_audit",
    "forbidden_dependency_check",
    "function_signature",
    "functions_with_filter",
    "get_declared_reexports",
    "get_exports",
    "get_imports",
    "get_reexports",
    "get_similar_code",
    "item_attributes",
    "items_with_attribute",
    "missing_docs_audit",
    "module_dependencies",
    "module_tree",
    "mut_static_audit",
    "overlaps",
    "pub_use_pub_type_audit",
    "re_export_chain",
    "recursion_check",
    "recursive_callers_count",
    "search",
    "semantic_overlaps",
    "similar_to_item",
    "unsafe_audit",
    "who_calls",
    "who_imports",
    "who_uses",
    "who_uses_summary",
    "workspace_stats",
];

#[test]
fn test_router_creation() {
    let _router = test_router();
    // Just verify it can be created
    assert!(true);
}

#[test]
fn canonical_read_alternatives_remain_registered() {
    let router = test_router();
    for name in ["workspace", "discover", "observe"] {
        assert!(
            router
                .tool_router
                .list_all()
                .iter()
                .any(|tool| tool.name.as_ref() == name),
            "missing registered tool {name}"
        );
    }
    let workspace = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "workspace")
        .expect("workspace registered");
    let description = workspace.description.as_deref().unwrap_or_default();
    assert!(
        description.contains("returned_range"),
        "workspace description must truthfully document returned_range SHA-256: {description}"
    );
    assert!(
        !description.contains("full-file SHA-256"),
        "workspace description must not falsely claim full-file SHA-256: {description}"
    );
    assert!(
        description.contains("131072"),
        "workspace description must document default max_bytes=131072: {description}"
    );
    let schema = serde_json::to_string(&workspace.input_schema).expect("schema serializes");
    for needle in [
        "workspace",
        "action",
        "files",
        "read",
        "search",
        "instructions",
        "status",
        "prepare",
        "reset",
        "max_bytes",
        "range",
        "line_numbers",
        "start_line",
        "end_line",
        "offset",
        "length",
        "strict",
        "lossy",
        "query",
        "literal",
        "regex",
        "case_sensitive",
        "extensions",
        "path_contains",
        "max_files",
        "max_total_bytes",
        "max_file_bytes",
        "preview_bytes",
        "target_path",
    ] {
        assert!(schema.contains(needle), "schema missing {needle}: {schema}");
    }
}

#[test]
fn canonical_envelope_is_single_parse_json_and_hoists_existing_metadata() {
    let original_v1 = serde_json::json!({
        "status": "requires_setup",
        "focus": {"qualified_name": "sample::focus", "omitted_null": null},
        "freshness": {"graph": "stale"},
        "pagination": {"offset": 4, "limit": 2},
        "timings": {"total_ms": 7},
        "cost": {"class": "cheap"},
        "payload": {"kept": true, "nested_null": null, "arr": [null, 1]}
    });
    let original_v2 = serde_json::json!({
        "status": {"answered": false, "complete": false, "exhaustive": false},
        "focus": {"qualified_name": "sample::focus", "omitted_null": null},
        "freshness": {"graph": "stale"},
        "page": {"offset": 4, "limit": 2},
        "timings": {"total_ms": 7},
        "cost": {"class": "cheap"},
        "payload": {"kept": true, "nested_null": null, "arr": [null, 1]}
    });
    let expected_data = serde_json::json!({"payload": {"kept": true, "arr": [null, 1]}});
    let expected_focus = serde_json::json!({"qualified_name": "sample::focus"});

    // All canonical verbs hoist `status` and metadata slots symmetrically by
    // removal AND strip nested null object members in the same single
    // `serde_json::Value` pass. Track 4: the read verbs emit native envelope v2
    // (`status` as three facts, `page`); the edit verbs keep envelope v1
    // (`status` word, `pagination`).
    for verb in ["discover", "observe", "simulate", "act"] {
        let read_verb = matches!(verb, "discover" | "observe");
        let original = if read_verb {
            &original_v2
        } else {
            &original_v1
        };
        let result = CallToolResult::success(vec![rmcp::model::ContentBlock::text(
            serde_json::to_string(original).expect("serialize fixture"),
        )]);
        let wrapped = canonical_envelope(verb, result).expect("wrap fixture");
        assert_eq!(wrapped.content.len(), 1);
        let envelope = envelope_json(&wrapped);
        let page = if read_verb { "page" } else { "pagination" };
        if read_verb {
            // On-point slice 6c (changed on purpose, the lean envelope): `v: 2` is
            // `CANONICAL_ENVELOPE_VERSION`, and the read tools echo no `request_kind`.
            assert_eq!(CANONICAL_ENVELOPE_VERSION, "rmc.canonical-envelope.v2");
            assert_eq!(envelope["v"], 2, "{envelope:#}");
            assert!(envelope.get("schema_version").is_none(), "{envelope:#}");
            assert!(envelope.get("request_kind").is_none(), "{envelope:#}");
            assert_eq!(
                status_facts(&envelope),
                (false, false, false),
                "{envelope:#}"
            );
        } else {
            assert_eq!(envelope["request_kind"], verb);
            assert_eq!(envelope["schema_version"], EDIT_ENVELOPE_VERSION);
            assert_eq!(envelope["status"], "requires_setup");
        }
        assert_eq!(envelope["focus"], expected_focus);
        assert_eq!(envelope["freshness"], original["freshness"]);
        assert_eq!(envelope[page], original[page]);
        assert_eq!(envelope["timings"], original["timings"]);
        assert_eq!(envelope["cost"], original["cost"]);
        assert_eq!(envelope["data"], expected_data, "{verb}: {envelope:#}");
        for hoisted in ["status", "focus", "freshness", page, "timings", "cost"] {
            assert!(
                envelope["data"].get(hoisted).is_none(),
                "{verb} duplicated hoisted slot `{hoisted}` inside data: {envelope:#}"
            );
        }
    }
}

#[test]
fn canonical_envelope_sends_no_null_slots() {
    let mut result = CallToolResult::success(vec![rmcp::model::ContentBlock::text(
        r#"{"status":{"answered":true,"complete":true,"exhaustive":true},"focus":null,"nested":{"drop":null,"keep":1,"arr":[null]},"timings":{"total_ms":3}}"#,
    )]);
    result.structured_content = Some(serde_json::json!({"drop": null, "keep": [null, 2]}));
    let wrapped = canonical_envelope("discover", result).expect("wrap fixture");
    let envelope = envelope_json(&wrapped);
    let object = envelope.as_object().expect("envelope object");
    for slot in [
        "focus",
        "freshness",
        "page",
        "pagination",
        "cost",
        "diagnostics",
    ] {
        assert!(!object.contains_key(slot), "{slot}: {envelope:#}");
    }
    assert_eq!(envelope["timings"]["total_ms"], 3);
    // On-point slice 6a: `ok` is the three facts true.
    assert_eq!(status_facts(&envelope), (true, true, true), "{envelope:#}");
    assert!(envelope["data"].get("status").is_none(), "{envelope:#}");
    assert!(envelope["data"].get("timings").is_none(), "{envelope:#}");
    // Single-pass null drop removes both null top-level slots and nested null
    // object members inside `data` and `structured_content`, while keeping
    // array-element `null`s intact.
    assert!(envelope["data"].get("focus").is_none(), "{envelope:#}");
    assert_eq!(
        envelope["data"]["nested"],
        serde_json::json!({"keep": 1, "arr": [null]}),
        "{envelope:#}"
    );
    assert_eq!(
        wrapped.structured_content,
        Some(serde_json::json!({"keep": [null, 2]}))
    );
}

#[test]
fn canonical_envelope_converts_extra_structured_content_to_diagnostics() {
    let result = CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(
            r#"{"status":"ok","diagnostics":[{"kind":"primary","note":null}]}"#,
        ),
        rmcp::model::ContentBlock::text(
            r#"{"kind":"read_freshness","session_freshness":"pending_local","extra_null":null}"#,
        ),
    ]);

    let wrapped = canonical_envelope("observe", result).expect("wrap caveat fixture");
    let envelope = envelope_json(&wrapped);
    assert_eq!(wrapped.content.len(), 1);
    assert_eq!(
        envelope["diagnostics"][0],
        serde_json::json!({"kind": "primary"})
    );
    assert_eq!(
        envelope["diagnostics"][1],
        serde_json::json!({
            "kind": "read_freshness",
            "session_freshness": "pending_local",
        })
    );
    assert!(
        envelope["data"].get("diagnostics").is_none(),
        "{envelope:#}"
    );
}

#[test]
fn canonical_envelope_rejects_malformed_primary_content() {
    let result = CallToolResult::success(vec![rmcp::model::ContentBlock::text("not JSON")]);
    let error = canonical_envelope("simulate", result)
        .expect_err("malformed canonical primary content must be an internal error");

    assert_eq!(error.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    assert!(error.message.as_ref().contains("malformed JSON"));
}

#[test]
fn canonical_action_modes_share_one_envelope_shape() {
    let wrap = |request_kind, payload: serde_json::Value| {
        let result = CallToolResult::success(vec![rmcp::model::ContentBlock::text(
            serde_json::to_string(&payload).expect("serialize action fixture"),
        )]);
        envelope_json(&canonical_envelope(request_kind, result).expect("canonical envelope"))
    };
    let envelopes = [
        wrap("simulate", serde_json::json!({"token": {"plan_hash": "a"}})),
        wrap("simulate", serde_json::json!({"gate": "pass"})),
        wrap(
            "act",
            serde_json::json!({"status": "applied", "mode": "immediate"}),
        ),
        wrap(
            "act",
            serde_json::json!({"status": "applied", "mode": "tokened"}),
        ),
    ];
    let expected: Vec<_> = envelopes[0].as_object().unwrap().keys().cloned().collect();
    for envelope in envelopes {
        assert_eq!(
            envelope
                .as_object()
                .unwrap()
                .keys()
                .cloned()
                .collect::<Vec<_>>(),
            expected
        );
        // Slots with no value (focus, freshness, pagination, timings, cost) and an
        // empty diagnostics list are not sent.
        assert_eq!(
            expected,
            ["data", "request_kind", "schema_version", "status"]
        );
    }
}

#[test]
fn test_router_with_sync_manager() {
    use std::sync::Arc;
    let sync_mgr = Arc::new(rmc_runtime::SyncManager::new(300));
    let _router = SearchToolRouter::with_sync_manager(sync_mgr, artifact_root()).unwrap();
    assert!(_router.runtime.sync_manager().is_some());
}

#[test]
fn registered_tool_inventory_excludes_redundant_absolute_file_tools() {
    use std::collections::BTreeSet;

    let router = test_router();
    let tools = router.tool_router.list_all();
    let registered_names = tools
        .iter()
        .map(|tool| tool.name.as_ref())
        .collect::<BTreeSet<_>>();
    let inventory_names = REGISTERED_TOOL_INVENTORY
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();

    assert_eq!(
        tools.len(),
        registered_names.len(),
        "registered MCP tool names should be unique"
    );
    assert_eq!(
        REGISTERED_TOOL_INVENTORY.len(),
        inventory_names.len(),
        "inventory should not contain duplicate names"
    );

    let missing_from_inventory = registered_names
        .difference(&inventory_names)
        .copied()
        .collect::<Vec<_>>();
    let stale_inventory_entries = inventory_names
        .difference(&registered_names)
        .copied()
        .collect::<Vec<_>>();

    assert!(
        missing_from_inventory.is_empty(),
        "registered MCP tools missing inventory entries: {missing_from_inventory:?}"
    );
    assert!(
        stale_inventory_entries.is_empty(),
        "inventory entries no longer registered as MCP tools: {stale_inventory_entries:?}"
    );

    for &name in CANONICAL_AGENT_TOOL_NAMES {
        assert!(
            registered_names.contains(name),
            "missing canonical five-verb MCP tool {name}"
        );
    }
    #[cfg(feature = "rust-edit")]
    assert_eq!(
        registered_names.len(),
        7,
        "rust-edit build must expose exactly 7 registered tools"
    );
    #[cfg(not(feature = "rust-edit"))]
    assert_eq!(
        registered_names.len(),
        5,
        "default build must expose exactly 5 registered tools"
    );
    assert_eq!(
        RETIRED_LEGACY_TOOL_INVENTORY.len(),
        40,
        "exactly 40 legacy granular tools were retired"
    );
    assert_eq!(
        RETIRED_WORKSPACE_TOOL_INVENTORY.len(),
        10,
        "exactly 10 legacy workspace/lifecycle/status tools were collapsed into workspace"
    );

    for removed in [
        "act_verified",
        "read_file_content",
        "get_dependencies",
        "get_call_graph",
        "analyze_complexity",
    ]
    .into_iter()
    .chain(RETIRED_LEGACY_TOOL_INVENTORY.iter().copied())
    .chain(RETIRED_WORKSPACE_TOOL_INVENTORY.iter().copied())
    {
        assert!(
            !registered_names.contains(removed),
            "removed/retired tool remains registered: {removed}"
        );
        assert!(
            !inventory_names.contains(removed),
            "removed/retired tool remains inventoried: {removed}"
        );
    }
}

#[test]
fn removed_absolute_file_params_are_absent_from_router_schema() {
    let schemas = serde_json::to_string(&test_router().tool_router.list_all())
        .expect("registered schemas serialize");
    for removed in [
        "read_file_content",
        "get_dependencies",
        "get_call_graph",
        "analyze_complexity",
        "FileContentParams",
        "GetDependenciesParams",
        "GetCallGraphParams",
        "AnalyzeComplexityParams",
    ] {
        assert!(
            !schemas.contains(removed),
            "removed parameter remains: {removed}"
        );
    }
}

#[test]
fn workspace_surface_registers_unified_tool_and_retires_ten_legacy_routes() {
    use std::collections::BTreeSet;

    let router = test_router();
    let tools = router.tool_router.list_all();
    let names = tools
        .iter()
        .map(|tool| tool.name.as_ref())
        .collect::<BTreeSet<_>>();

    for name in [
        "workspace",
        #[cfg(feature = "rust-edit")]
        "simulate",
        #[cfg(feature = "rust-edit")]
        "act",
    ] {
        assert!(names.contains(name), "missing registered MCP tool {name}");
    }
    for retired in RETIRED_WORKSPACE_TOOL_INVENTORY
        .iter()
        .chain(RETIRED_EDIT_TOOL_INVENTORY.iter())
    {
        assert!(
            !names.contains(*retired),
            "retired route remains registered: {retired}"
        );
    }

    let workspace_tool = tools
        .iter()
        .find(|tool| tool.name.as_ref() == "workspace")
        .expect("workspace registered");
    let schema =
        serde_json::to_string(&workspace_tool.input_schema).expect("workspace schema serializes");
    for needle in [
        "workspace",
        "files",
        "read",
        "search",
        "instructions",
        "status",
        "prepare",
        "reset",
        "view",
        "scope",
        "embedding_profile",
    ] {
        assert!(
            schema.contains(needle),
            "workspace schema missing {needle}: {schema}"
        );
    }

    let description = workspace_tool.description.as_deref().unwrap_or_default();
    for removed in [
        "verification readiness",
        "compile readiness",
        "sandbox readiness",
        "ticket readiness",
        "full-file SHA-256",
    ] {
        assert!(
            !description.contains(removed),
            "workspace retained {removed}: {description}"
        );
    }
}

#[test]
fn all_registered_workspace_tools_advertise_uniform_top_level_workspace_without_directory() {
    fn has_property_named(value: &serde_json::Value, key: &str) -> bool {
        match value {
            serde_json::Value::Object(map) => {
                if map
                    .get("properties")
                    .and_then(serde_json::Value::as_object)
                    .is_some_and(|props| props.contains_key(key))
                {
                    return true;
                }
                map.values().any(|child| has_property_named(child, key))
            }
            serde_json::Value::Array(items) => {
                items.iter().any(|child| has_property_named(child, key))
            }
            _ => false,
        }
    }

    let router = test_router();
    for tool in router.tool_router.list_all() {
        let schema = serde_json::to_value(tool.input_schema.as_ref()).expect("schema JSON");
        assert_eq!(
            schema["type"], "object",
            "tool `{}` root schema must be type=object: {schema}",
            tool.name
        );
        for forbidden in ["oneOf", "anyOf", "allOf", "if", "then", "else"] {
            assert!(
                schema.get(forbidden).is_none(),
                "tool `{}` root schema must not use top-level `{forbidden}` (rejected by strict MCP/LLM clients): {schema}",
                tool.name
            );
        }
        assert!(
            !has_property_named(&schema, "directory"),
            "tool `{}` schema must not advertise legacy `directory` property: {schema}",
            tool.name
        );
        if tool.name.as_ref() != "tool_schema" {
            let has_top_level_workspace = schema
                .get("properties")
                .and_then(|p| p.get("workspace"))
                .is_some();
            assert!(
                has_top_level_workspace,
                "tool `{}` must advertise top-level `workspace`: {schema}",
                tool.name
            );
        }
    }
}

/// End-to-end test of the envelope status on the on-point fixture (slice 0c
/// part 2 of `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use serde_json::json;

    use super::super::test_support::on_point_call;

    #[tokio::test]
    async fn defect_15_i_1_the_status_is_three_facts() {
        // A true zero: no `#[async_trait]` in `transport`, whose only gaps are derive
        // lines.
        let envelope = on_point_call(
            "discover",
            json!({
                "mode": "by_attribute",
                "params": { "pattern": "async_trait", "scope": { "crate_name": "transport" } }
            }),
        )
        .await;
        assert!(envelope["error"].is_null(), "{envelope:#}");
        // Is the answer complete, is the list exhaustive, is there an answer at all.
        let status = &envelope["status"];
        assert!(
            status.as_object().is_some_and(|facts| facts.len() >= 3),
            "status is three separate facts, not one word: {status}"
        );
        // On-point slice 6a: exactly the three facts; a proved zero is no answer,
        // complete and exhaustive (the v1 `empty`).
        let keys = status
            .as_object()
            .map(|facts| facts.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        assert_eq!(keys, ["answered", "complete", "exhaustive"], "{status}");
        assert_eq!(
            super::super::test_support::status_facts(&envelope),
            (false, true, true),
            "{envelope:#}"
        );
        // A list with rows is answered; `page` says whether more exist.
        let found = on_point_call(
            "discover",
            json!({ "mode": "lookup", "params": { "name": "config::paths::data_dir" } }),
        )
        .await;
        assert!(found["status"]["answered"] == true, "{found:#}");
        // On-point slice 6c (changed on purpose): the page leaves out its default list,
        // `candidates`, and its default offset, 0.
        assert!(found["page"].get("list").is_none(), "{found:#}");
        assert!(found["page"].get("offset").is_none(), "{found:#}");
        assert!(found["page"]["has_more"].is_boolean(), "{found:#}");
    }
}

/// On-point output format: every tool's result, as `call_tool` sends it
/// (`sent_result`), is indented JSON, and each source text is a plain-text
/// block of its own after it.
mod output_format {
    use rmc_tools_params_request::{BuildCodemapParams, WorkspaceParams};
    use rmcp::handler::server::wrapper::Parameters;
    use rmcp::model::CallToolResult;
    use serde_json::{Value, json};

    use super::super::test_support::{first_text, on_point_router};
    use super::super::{ToolSchemaParams, sent_result};

    const FILE: &str = "crates/config/src/paths.rs";

    fn fixture() -> &'static rmc_tools_test_support::on_point_fixture::OnPoint {
        rmc_tools_test_support::on_point_fixture::on_point()
    }

    fn texts(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .map(|content| content.as_text().expect("a text block").text.clone())
            .collect()
    }

    /// The JSON block: two-space indentation, one member per line.
    fn indented_json(text: &str) -> Value {
        assert!(text.starts_with("{\n  \""), "indented JSON: {text}");
        serde_json::from_str(text).expect("the block is JSON")
    }

    async fn read_tool(tool: &str, request: Value) -> CallToolResult {
        let router = on_point_router();
        let args = json!({ "workspace": fixture().directory(), "request": request })
            .as_object()
            .cloned()
            .expect("object arguments");
        let result = match tool {
            "discover" => router.discover(args).await,
            _ => router.observe(args).await,
        };
        sent_result(tool, result.expect("a result"))
    }

    #[tokio::test]
    async fn discover_sends_indented_json() {
        let result = read_tool(
            "discover",
            json!({ "mode": "lookup", "params": { "name": "config::paths::data_dir" } }),
        )
        .await;
        let blocks = texts(&result);
        assert_eq!(blocks.len(), 1, "{blocks:#?}");
        assert_eq!(indented_json(&blocks[0])["v"], 2);
    }

    #[tokio::test]
    async fn observe_show_body_sends_its_source_in_a_block_of_its_own() {
        let result = read_tool(
            "observe",
            json!({ "lens": "show_body", "params": { "qualified_name": "config::paths::data_dir" } }),
        )
        .await;
        let blocks = texts(&result);
        assert_eq!(blocks.len(), 2, "{blocks:#?}");
        let value = indented_json(&blocks[0]);
        assert_eq!(value["data"]["body"]["text_block"], 1, "{value:#}");
        assert!(
            blocks[1].starts_with(&format!("// {FILE}:")),
            "{}",
            blocks[1]
        );
        assert!(blocks[1].contains("fn data_dir"), "{}", blocks[1]);
        // No source text in the JSON: the body has no `text`, and no string holds a
        // line break.
        assert!(value["data"]["body"].get("text").is_none(), "{value:#}");
        assert!(
            !blocks[0].contains("\\n"),
            "no escaped lines: {}",
            blocks[0]
        );
    }

    #[tokio::test]
    async fn workspace_read_sends_its_content_in_a_block_of_its_own() {
        let router = on_point_router();
        let ws = fixture().directory();
        let call = |payload: Value| async {
            let params: WorkspaceParams = serde_json::from_value(payload).expect("read params");
            texts(&sent_result(
                "workspace",
                router.workspace(Parameters(params)).await.expect("read"),
            ))
        };

        let blocks = call(json!({
            "action": "read",
            "workspace": ws,
            "path": FILE,
            "range": { "mode": "lines", "start_line": 1, "end_line": 3 },
        }))
        .await;
        assert_eq!(blocks.len(), 2, "{blocks:#?}");
        let read_json = indented_json(&blocks[0]);
        assert_eq!(read_json["content_block"], 1);
        assert_eq!(
            read_json["token_cost"].as_u64(),
            Some((blocks[0].len() + blocks[1].len()).div_ceil(4) as u64)
        );
        let (header, text) = blocks[1].split_once('\n').expect("a header line");
        assert_eq!(header, format!("// {FILE}:1-3"));
        let source = fixture().read(FILE);
        let raw_three: String = source.split_inclusive('\n').take(3).collect();
        let expected_numbered: String = raw_three
            .split_inclusive('\n')
            .enumerate()
            .map(|(i, line)| format!("{}: {line}", i + 1))
            .collect();
        assert_eq!(text, expected_numbered);
        assert!(read_json.get("sha256").is_none() && read_json.get("workspace").is_none());
        assert!(read_json.get("returned_bytes").is_none(), "{read_json:#}");

        // Explicit view="full" preserves legacy 18-field metadata verbatim.
        let full_blocks = call(json!({
            "action": "read",
            "workspace": ws,
            "path": FILE,
            "range": { "mode": "lines", "start_line": 1, "end_line": 3 },
            "view": "full",
        }))
        .await;
        let full_json = indented_json(&full_blocks[0]);
        assert_eq!(
            full_json["returned_bytes"].as_u64(),
            Some(raw_three.len() as u64)
        );
        assert_eq!(full_json["hash_scope"], "returned_range");
        assert!(full_json["sha256"].is_string());
        assert_eq!(full_blocks[1], blocks[1]);
        assert!(read_json["token_cost"].as_u64() < full_json["token_cost"].as_u64());

        // Omitted range defaults to lines 1..=200 without clamping; line_numbers=false
        // stays raw.
        let omitted_blocks = call(json!({
            "action": "read",
            "workspace": ws,
            "path": FILE,
        }))
        .await;
        let omitted_json = indented_json(&omitted_blocks[0]);
        assert!(omitted_json.get("range_clamped_to_eof").is_none());
        assert!(omitted_json["total_lines"].is_u64());
        assert!(omitted_blocks[1].contains("\n1: "));

        let raw_blocks = call(json!({
            "action": "read",
            "workspace": ws,
            "path": FILE,
            "range": { "mode": "lines", "start_line": 1, "end_line": 3 },
            "line_numbers": false,
            "view": "full",
        }))
        .await;
        let raw_json = indented_json(&raw_blocks[0]);
        assert_eq!(raw_json["line_numbers"], false);
        assert_eq!(raw_json["sha256"], full_json["sha256"]);
        assert_eq!(raw_json["returned_bytes"], full_json["returned_bytes"]);
        let (_, raw_text) = raw_blocks[1].split_once('\n').expect("raw header");
        assert_eq!(raw_text, raw_three);

        // Compact bytes mode emits coordinate_mode="bytes" + returned_bytes, raw text,
        // no sha256.
        let bytes_blocks = call(json!({
            "action": "read",
            "workspace": ws,
            "path": FILE,
            "range": { "mode": "bytes", "offset": 0, "length": 5 },
        }))
        .await;
        assert_eq!(bytes_blocks.len(), 2);
        let bytes_json = indented_json(&bytes_blocks[0]);
        assert_eq!(bytes_json["coordinate_mode"], "bytes");
        assert_eq!(bytes_json["returned_bytes"], 5);
        assert!(bytes_json.get("sha256").is_none() && bytes_json.get("total_lines").is_none());
        assert_eq!(
            bytes_blocks[1],
            format!("// {FILE}, bytes 0-5\n{}", &source[..5])
        );
    }

    #[tokio::test]
    async fn workspace_files_compact_sends_paths_block_and_full_keeps_entries() {
        let router = on_point_router();
        let ws = fixture().directory();
        let call = |payload: Value| async {
            let params: WorkspaceParams = serde_json::from_value(payload).expect("files params");
            texts(&sent_result(
                "workspace",
                router.workspace(Parameters(params)).await.expect("files"),
            ))
        };

        let blocks = call(json!({ "action": "files", "workspace": ws, "max_depth": 2 })).await;
        assert_eq!(blocks.len(), 2, "{blocks:#?}");
        let meta = indented_json(&blocks[0]);
        assert_eq!(meta["paths_block"], 1);
        assert!(meta.get("workspace").is_none() && meta.get("entries").is_none());
        assert_eq!(
            meta["token_cost"].as_u64(),
            Some((blocks[0].len() + blocks[1].len()).div_ceil(4) as u64)
        );
        let lines: Vec<&str> = blocks[1].lines().collect();
        assert_eq!(lines.len(), meta["returned"].as_u64().unwrap() as usize);
        assert!(lines.contains(&"crates/") && lines.contains(&"Cargo.toml"));

        let empty_blocks = call(json!({
            "action": "files",
            "workspace": ws,
            "entry_type": "file",
            "extensions": ["nonexistent_ext_xyz"],
        }))
        .await;
        assert_eq!(empty_blocks.len(), 1, "{empty_blocks:#?}");
        let empty_meta = indented_json(&empty_blocks[0]);
        assert_eq!(empty_meta["returned"], 0);
        assert!(empty_meta.get("paths_block").is_none() && empty_meta.get("entries").is_none());

        let full_blocks = call(json!({
            "action": "files",
            "workspace": ws,
            "max_depth": 2,
            "view": "full",
        }))
        .await;
        assert_eq!(full_blocks.len(), 1);
        let full_meta = indented_json(&full_blocks[0]);
        assert!(full_meta["workspace"].is_string() && full_meta["entries"].is_array());
        assert!(full_meta.get("paths_block").is_none());
        assert!(meta["token_cost"].as_u64() < full_meta["token_cost"].as_u64());
    }

    #[tokio::test]
    async fn workspace_status_build_codemap_and_tool_schema_send_indented_json() {
        let router = on_point_router();
        let status: WorkspaceParams = serde_json::from_value(json!({
            "action": "status",
            "workspace": fixture().directory(),
        }))
        .expect("status params");
        let status = router.workspace(Parameters(status)).await.expect("status");
        indented_json(&texts(&sent_result("workspace", status))[0]);

        let codemap: BuildCodemapParams = serde_json::from_value(json!({
            "workspace": fixture().directory(),
            "seed_qualified_names": ["config::paths::data_dir"],
        }))
        .expect("codemap params");
        let codemap = router
            .build_codemap(Parameters(codemap))
            .await
            .expect("codemap");
        let raw_codemap = texts(&codemap);
        let sent_codemap = texts(&sent_result("build_codemap", codemap));
        assert_eq!(sent_codemap, raw_codemap);
        let codemap_json = indented_json(&sent_codemap[0]);
        assert_eq!(
            codemap_json["token_cost"].as_u64(),
            Some(sent_codemap[0].len().div_ceil(4) as u64)
        );

        let schema = router
            .tool_schema(Parameters(ToolSchemaParams {
                name: "discover".to_owned(),
            }))
            .await
            .expect("tool_schema");
        let raw: Value = serde_json::from_str(&first_text(&schema)).expect("schema JSON");
        let blocks = texts(&sent_result("tool_schema", schema));
        assert_eq!(blocks.len(), 1);
        // The schema is the tool's own, nulls included: only its layout changes.
        assert_eq!(indented_json(&blocks[0]), raw);
    }

    #[tokio::test]
    async fn build_codemap_mermaid_and_outline_send_two_blocks_with_token_cost() {
        let router = on_point_router();
        for (format, block_key, needle) in [
            ("mermaid", "mermaid_block", "flowchart LR\n"),
            ("outline", "outline_block", "config::paths::data_dir"),
        ] {
            let params: BuildCodemapParams = serde_json::from_value(json!({
                "workspace": fixture().directory(),
                "seed_qualified_names": [
                    "config::paths::data_dir",
                    "config::paths::missing_seed"
                ],
                "format": format,
            }))
            .expect("codemap params");
            let raw = router
                .build_codemap(Parameters(params))
                .await
                .expect("codemap text format");
            let raw_blocks = texts(&raw);
            let blocks = texts(&sent_result("build_codemap", raw));
            assert_eq!(blocks, raw_blocks, "{format} should pass through unchanged");
            assert_eq!(blocks.len(), 2, "{blocks:#?}");
            let meta = indented_json(&blocks[0]);
            assert_eq!(meta["format"], format);
            assert_eq!(meta[block_key], 1);
            assert!(meta.get("prompt").is_none(), "{meta:#}");
            assert!(meta["snapshot_id"].is_string(), "{meta:#}");
            assert!(meta["generated_at_unix"].is_u64(), "{meta:#}");
            assert!(meta["stats"]["node_count"].as_u64().is_some_and(|n| n >= 1));
            assert!(
                meta["diagnostics"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item.as_str().is_some_and(|s| s.contains("missing_seed")))
                }),
                "{meta:#}"
            );
            let total_bytes: usize = blocks.iter().map(String::len).sum();
            assert_eq!(
                meta["token_cost"].as_u64(),
                Some(total_bytes.div_ceil(4) as u64)
            );
            assert!(blocks[1].contains(needle), "{}", blocks[1]);
        }
    }
}

/// Track 4 Slice 1: Frozen old-vs-new wire comparison baseline harness.
///
/// Compares the exact MCP `ContentBlock::Text` outputs (indented JSON +
/// plain-text source blocks after `wire_text::render_blocks`) and full RPC
/// errors `(code, message, data)` directly against the tracked pre-Track-4
/// baseline in `crates/rmc-server/tests/fixtures/track-4-wire-baseline.json`,
/// failing closed if the baseline is absent unless `UPDATE_TRACK4_BASELINE=1`
/// is explicitly set.
mod track4_wire_baseline {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use rmc_tools_params_request::{BuildCodemapParams, WorkspaceParams};
    use rmc_tools_test_support::on_point_fixture::{
        MockOpenRouter, OnPoint, VOYAGE_PROFILE, off_runtime, on_point, repo_root,
    };
    use rmcp::ErrorData as McpError;
    use rmcp::handler::server::wrapper::Parameters;
    use rmcp::model::CallToolResult;
    use serde::{Deserialize, Serialize};
    use serde_json::{Value, json};

    use super::super::test_support::{
        artifact_root_path, on_point_router, test_unconfigured_router,
    };
    use super::super::{SearchToolRouter, ToolSchemaParams, sent_result};

    const BASELINE_REL_PATH: &str = "crates/rmc-server/tests/fixtures/track-4-wire-baseline.json";

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct RecordedCase {
        kind: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parsed_json: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_data: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_wire_bytes: Option<usize>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct FrozenBaseline {
        version: u32,
        cases: BTreeMap<String, RecordedCase>,
    }

    fn baseline_path() -> PathBuf {
        repo_root().join(BASELINE_REL_PATH)
    }

    fn text_blocks(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .map(|content| content.as_text().expect("MCP text block").text.clone())
            .collect()
    }

    fn replace_paths(mut text: String, replacements: &[(&str, &str)]) -> String {
        for (needle, placeholder) in replacements {
            if !needle.is_empty() {
                text = text.replace(needle, placeholder);
            }
        }
        text
    }

    fn is_lowercase_hex_64(s: &str) -> bool {
        s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn is_lowercase_hex_short(s: &str) -> bool {
        (8..64).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// Normalize volatile runtime-only fields (snapshot hashes, timestamps,
    /// wall-clock timings, dynamic workspace paths, and snapshot_id
    /// embedded inside cursors) while preserving exact structure, field
    /// names, types, ordering, and non-volatile values.
    fn normalize_json_value(value: &mut Value, replacements: &[(&str, &str)]) {
        match value {
            Value::String(s) => {
                *s = replace_paths(std::mem::take(s), replacements);
            }
            Value::Array(items) => {
                for item in items {
                    normalize_json_value(item, replacements);
                }
            }
            Value::Object(map) => {
                let keys: Vec<String> = map.keys().cloned().collect();
                for key in keys {
                    match key.as_str() {
                        "snapshot_id"
                        | "graph_id"
                        | "workspace_hash"
                        | "fingerprint"
                        | "target_fingerprint"
                        | "source_fingerprint"
                        | "policy_id"
                        | "workspace_identity"
                        | "plan_hash"
                        | "digest"
                        | "token_id"
                        | "type_table"
                        | "snapshot_fingerprint"
                        | "current_fingerprint"
                        | "workspace_fingerprint"
                        | "stale_against"
                        | "input_fingerprint"
                        | "capture_fingerprint"
                        | "graph_fingerprint"
                        | "snapshot" => {
                            if let Some(v) = map.get_mut(&key)
                                && v.is_string()
                            {
                                *v = Value::String(format!("<{}>", key.to_ascii_uppercase()));
                            }
                        }
                        "seeds" => {
                            if let Some(Value::Array(items)) = map.get_mut(&key) {
                                for item in items.iter_mut() {
                                    if let Value::String(hex) = item
                                        && is_lowercase_hex_64(hex)
                                    {
                                        *item = Value::String("<SEED_64>".to_owned());
                                    } else {
                                        normalize_json_value(item, replacements);
                                    }
                                }
                            }
                        }
                        "unit" => {
                            if let Some(Value::Array(bytes)) = map.get_mut(&key)
                                && bytes.len() == 32
                                && bytes.iter().all(Value::is_u64)
                            {
                                *map.get_mut(&key).unwrap() =
                                    Value::String("<UNIT_ID_32>".to_owned());
                            } else if let Some(child) = map.get_mut(&key) {
                                normalize_json_value(child, replacements);
                            }
                        }
                        "built_at" | "created_at" | "updated_at" | "last_prepared_at"
                        | "issued_at" | "expires_at" | "timestamp" | "indexed_at"
                        | "generated_at_unix" => {
                            if let Some(v) = map.get_mut(&key)
                                && (v.is_string() || v.is_number())
                            {
                                *v = Value::String(format!("<{}>", key.to_ascii_uppercase()));
                            }
                        }
                        "duration_ms" | "elapsed_ms" | "total_ms" | "build_ms" | "query_ms"
                        | "started_secs_ago" | "finished_secs_ago" | "age_secs" | "latency_ms"
                        | "pid" => {
                            if let Some(v) = map.get_mut(&key)
                                && v.is_number()
                            {
                                *v = Value::String(format!("<{}>", key.to_ascii_uppercase()));
                            }
                        }
                        "timings" => {
                            if let Some(Value::Object(t)) = map.get_mut(&key) {
                                for (_, tv) in t.iter_mut() {
                                    if tv.is_number() {
                                        *tv = Value::String("<TIMING_MS>".to_owned());
                                    }
                                }
                            }
                        }
                        "next_cursor" => {
                            if let Some(Value::String(raw_cursor)) = map.get_mut(&key) {
                                // Cursors carry snapshot_id; normalize opaque cursor token while
                                // preserving presence & non-emptiness.
                                assert!(!raw_cursor.is_empty(), "next_cursor must be non-empty");
                                *raw_cursor = "<NEXT_CURSOR>".to_owned();
                            }
                        }
                        "candidates" => {
                            if let Some(Value::Array(items)) = map.get_mut(&key) {
                                for item in items.iter_mut() {
                                    normalize_json_value(item, replacements);
                                }
                                // When similarity scores tie identically (e.g. mock cosine 0.9975),
                                // tie-break order uses workspace-path-derived NodeId. Canonicalize
                                // ties by qualified_name while strictly preserving score order.
                                let has_scores = items.iter().all(|i| {
                                    i.pointer("/match/score").and_then(Value::as_f64).is_some()
                                });
                                if has_scores && items.len() > 1 {
                                    items.sort_by(|a, b| {
                                        let sa = a
                                            .pointer("/match/score")
                                            .and_then(Value::as_f64)
                                            .unwrap_or(0.0);
                                        let sb = b
                                            .pointer("/match/score")
                                            .and_then(Value::as_f64)
                                            .unwrap_or(0.0);
                                        sb.total_cmp(&sa).then_with(|| {
                                            let qa = a
                                                .get("qualified_name")
                                                .and_then(Value::as_str)
                                                .unwrap_or("");
                                            let qb = b
                                                .get("qualified_name")
                                                .and_then(Value::as_str)
                                                .unwrap_or("");
                                            qa.cmp(qb)
                                        })
                                    });
                                }
                            }
                        }
                        "semantic_facts" => {
                            if let Some(child) = map.get_mut(&key) {
                                normalize_json_value(child, replacements);
                                normalize_type_table_indices(child);
                            }
                        }
                        "node_id" | "id" | "anchor_id" | "target_id" | "key" | "root"
                        | "parent_id" | "crate_id" | "from" | "to" => {
                            // 64-char lowercase hex hash derived from workspace_hash / snapshot_id.
                            if let Some(Value::String(hex)) = map.get_mut(&key)
                                && is_lowercase_hex_64(hex)
                            {
                                *hex = format!("<{}_64>", key.to_ascii_uppercase());
                            } else if let Some(child) = map.get_mut(&key) {
                                normalize_json_value(child, replacements);
                            }
                        }
                        "nodes" => {
                            if let Some(Value::Array(items)) = map.get_mut(&key) {
                                for item in items.iter_mut() {
                                    normalize_json_value(item, replacements);
                                    if let Some(obj) = item.as_object_mut()
                                        && let Some(Value::String(hex)) = obj.get_mut("id")
                                        && is_lowercase_hex_short(hex)
                                    {
                                        *hex = "<ID_HEX>".to_owned();
                                    }
                                }
                                if items.len() > 1
                                    && items.iter().all(|i| {
                                        i.get("qualified_name").and_then(Value::as_str).is_some()
                                    })
                                {
                                    items.sort_by(|a, b| {
                                        let qa = a
                                            .get("qualified_name")
                                            .and_then(Value::as_str)
                                            .unwrap_or("");
                                        let qb = b
                                            .get("qualified_name")
                                            .and_then(Value::as_str)
                                            .unwrap_or("");
                                        qa.cmp(qb)
                                    });
                                }
                            } else if let Some(child) = map.get_mut(&key) {
                                normalize_json_value(child, replacements);
                            }
                        }
                        "edges" => {
                            if let Some(Value::Array(items)) = map.get_mut(&key) {
                                let is_edge_id =
                                    |s: &str| is_lowercase_hex_short(s) || is_lowercase_hex_64(s);
                                for item in items.iter_mut() {
                                    if let Value::Array(tuple) = item
                                        && (3..=4).contains(&tuple.len())
                                        && tuple[0].as_str().is_some_and(is_edge_id)
                                        && tuple[1].as_str().is_some_and(is_edge_id)
                                    {
                                        tuple[0] = Value::String("<FROM_HEX>".to_owned());
                                        tuple[1] = Value::String("<TO_HEX>".to_owned());
                                    } else {
                                        normalize_json_value(item, replacements);
                                    }
                                }
                            } else if let Some(child) = map.get_mut(&key) {
                                normalize_json_value(child, replacements);
                            }
                        }
                        "best_below_threshold" => {
                            if let Some(Value::Object(bbt)) = map.get_mut(&key) {
                                for (_, child) in bbt.iter_mut() {
                                    normalize_json_value(child, replacements);
                                }
                                let swap = match (
                                    bbt.get("a")
                                        .and_then(|v| v.get("qualified_name"))
                                        .and_then(Value::as_str),
                                    bbt.get("b")
                                        .and_then(|v| v.get("qualified_name"))
                                        .and_then(Value::as_str),
                                ) {
                                    (Some(qa), Some(qb)) => qa > qb,
                                    _ => false,
                                };
                                if swap {
                                    let a = bbt.remove("a").unwrap();
                                    let b = bbt.remove("b").unwrap();
                                    bbt.insert("a".to_owned(), b);
                                    bbt.insert("b".to_owned(), a);
                                }
                            }
                        }
                        _ => {
                            if let Some(child) = map.get_mut(&key) {
                                normalize_json_value(child, replacements);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn normalize_type_table_indices(value: &mut Value) {
        match value {
            Value::Array(items) => {
                for item in items {
                    normalize_type_table_indices(item);
                }
            }
            Value::Object(map) => {
                if map.contains_key("owner")
                    && let Some(idx) = map.get_mut("index")
                    && idx.is_u64()
                {
                    *idx = Value::String("<TYPE_INDEX>".to_owned());
                }
                for child in map.values_mut() {
                    normalize_type_table_indices(child);
                }
            }
            _ => {}
        }
    }

    fn record_result(
        tool: &str,
        result: Result<CallToolResult, McpError>,
        replacements: &[(&str, &str)],
    ) -> RecordedCase {
        match result {
            Ok(raw_result) => {
                let sent = sent_result(tool, raw_result);
                let blocks = text_blocks(&sent);
                assert!(!blocks.is_empty(), "{tool} must return at least one block");
                let raw_wire_bytes = blocks.iter().map(|b| b.len()).sum::<usize>();
                let mut parsed: Value = serde_json::from_str(&blocks[0])
                    .unwrap_or_else(|e| panic!("{tool} block 0 is JSON ({e}): {}", blocks[0]));
                assert_eq!(
                    blocks[0],
                    rmc_tools_common::wire_text::render_json(&parsed),
                    "{tool} raw wire block 0 drifted from canonical wire_text formatting"
                );
                normalize_json_value(&mut parsed, replacements);
                // Preserve exact wire formatting on block 0 after volatile-field normalization,
                // and keep non-JSON source blocks (blocks[1..]) verbatim (path-normalized).
                let mut norm_blocks = Vec::with_capacity(blocks.len());
                norm_blocks.push(rmc_tools_common::wire_text::render_json(&parsed));
                for extra in blocks.iter().skip(1) {
                    norm_blocks.push(replace_paths(extra.clone(), replacements));
                }
                // Verify raw block 0 actually used wire_text formatting (not compact
                // single-line).
                assert!(
                    blocks[0].starts_with("{\n  \""),
                    "{tool} block 0 must be indented JSON: {}",
                    blocks[0]
                );
                RecordedCase {
                    kind: "ok".to_owned(),
                    blocks: norm_blocks,
                    parsed_json: Some(parsed),
                    error_code: None,
                    error_message: None,
                    error_data: None,
                    raw_wire_bytes: Some(raw_wire_bytes),
                }
            }
            Err(error) => {
                let message = replace_paths(error.message.into_owned(), replacements);
                let data = error.data.map(|mut d| {
                    normalize_json_value(&mut d, replacements);
                    d
                });
                RecordedCase {
                    kind: "err".to_owned(),
                    blocks: Vec::new(),
                    parsed_json: None,
                    error_code: Some(error.code.0),
                    error_message: Some(message),
                    error_data: data,
                    raw_wire_bytes: None,
                }
            }
        }
    }

    async fn call_read(
        router: &SearchToolRouter,
        tool: &str,
        args: Value,
    ) -> Result<CallToolResult, McpError> {
        let map = args.as_object().cloned().expect("object args");
        match tool {
            "discover" => router.discover(map).await,
            "observe" => router.observe(map).await,
            other => panic!("unexpected read tool: {other}"),
        }
    }

    /// Compare one case against the frozen baseline with the ONE documented
    /// allowlist rule: on `lookup_miss` responses whose
    /// `diagnostics[*].next_step.arguments.workspace` was previously
    /// omitted during `wire_token_cost(..., None)`, `/data/token_cost` may
    /// change if and only if the new value equals
    /// `actual_wire_bytes.div_ceil(4)`.
    fn assert_case_matches_baseline(name: &str, expected: &RecordedCase, actual: &RecordedCase) {
        assert_eq!(
            actual.kind, expected.kind,
            "case `{name}` ok/err kind drifted: expected={expected:#?} actual={actual:#?}"
        );
        if actual.kind == "err" {
            assert_eq!(
                actual.error_code, expected.error_code,
                "case `{name}` error_code"
            );
            assert_eq!(
                actual.error_message, expected.error_message,
                "case `{name}` error_message"
            );
            assert_eq!(
                actual.error_data, expected.error_data,
                "case `{name}` error_data"
            );
            return;
        }
        assert_eq!(
            actual.blocks.len(),
            expected.blocks.len(),
            "case `{name}` block count drifted"
        );
        // Non-JSON source blocks (blocks[1..]) must ALWAYS match byte-for-byte.
        for idx in 1..actual.blocks.len() {
            assert_eq!(
                actual.blocks[idx], expected.blocks[idx],
                "case `{name}` source block {idx} drifted"
            );
        }

        let scrub_run_variant_text = |mut s: String| -> String {
            for (prefix, suffix) in [("index/", ""), ("unit-inputs/", ".json")] {
                let mut search_from = 0;
                while let Some(rel) = s[search_from..].find(prefix) {
                    let start = search_from + rel + prefix.len();
                    let end = start + 64;
                    if end + suffix.len() <= s.len()
                        && s[start..end].bytes().all(|b| b.is_ascii_hexdigit())
                        && s[end..].starts_with(suffix)
                    {
                        s.replace_range(start..end, "<HASH_64>");
                        search_from = start + "<HASH_64>".len() + suffix.len();
                    } else {
                        search_from = start;
                    }
                }
            }
            const INODE_KEY: &str = "\"file_inode\": ";
            let mut search_from = 0;
            while let Some(rel) = s[search_from..].find(INODE_KEY) {
                let start = search_from + rel + INODE_KEY.len();
                let digits_len = s[start..].bytes().take_while(u8::is_ascii_digit).count();
                if digits_len > 0 {
                    s.replace_range(start..start + digits_len, "\"<INODE>\"");
                    search_from = start + "\"<INODE>\"".len();
                } else {
                    search_from = start;
                }
            }
            s
        };

        // Compare raw wire text blocks directly against the frozen pre-Track-4
        // `expected.blocks` (never re-rendering `expected.parsed_json` through
        // `wire_text::render_json`).
        let mut expected_blocks = expected.blocks.clone();
        let mut actual_blocks = actual.blocks.clone();
        expected_blocks[0] = scrub_run_variant_text(std::mem::take(&mut expected_blocks[0]));
        actual_blocks[0] = scrub_run_variant_text(std::mem::take(&mut actual_blocks[0]));

        // The frozen baseline was captured with `--features rust-edit` (7 registered
        // tools, 4 canonical agent tools: discover, observe, simulate, act).
        // Under the default zero-edit build, `workspace status` reports 5
        // registered tools, 2 canonical agent tools, and read-only mode; verify
        // that exact `tool_surface` and compare every other byte verbatim.
        #[cfg(not(feature = "rust-edit"))]
        if name == "v1_workspace_status" {
            let expected_zero_edit_surface = json!({
                "canonical_verb_count": 2,
                "canonical_verbs": ["observe", "discover"],
                "expected_count": 2,
                "mode": "read_only",
                "readiness": "ready",
                "registered_count": 2,
                "registered_tools": [
                    "build_codemap",
                    "discover",
                    "observe",
                    "tool_schema",
                    "workspace"
                ],
                "schema_lookup_tool": "tool_schema",
                "total_registered_tools": 5,
                "write_tools_enabled": false,
            });
            let actual_surface = actual
                .parsed_json
                .as_ref()
                .and_then(|v| v.get("tool_surface"))
                .expect("v1_workspace_status tool_surface");
            assert_eq!(
                actual_surface, &expected_zero_edit_surface,
                "zero-edit build tool_surface drifted: {}",
                actual_blocks[0]
            );
            let mut adjusted: Value =
                serde_json::from_str(&expected_blocks[0]).expect("expected status JSON");
            adjusted["tool_surface"] = expected_zero_edit_surface;
            expected_blocks[0] = rmc_tools_common::wire_text::render_json(&adjusted);
        }

        let is_lookup_miss = name.starts_with("discover_lookup_miss_");
        if actual_blocks != expected_blocks
            && let (Some(act_cost), Some(exp_cost)) = (
                actual
                    .parsed_json
                    .as_ref()
                    .and_then(|v| {
                        v.pointer("/data/token_cost")
                            .or_else(|| v.get("token_cost"))
                    })
                    .and_then(Value::as_u64),
                expected
                    .parsed_json
                    .as_ref()
                    .and_then(|v| {
                        v.pointer("/data/token_cost")
                            .or_else(|| v.get("token_cost"))
                    })
                    .and_then(Value::as_u64),
            )
            && act_cost != exp_cost
        {
            // Verify ONLY the single `/data/token_cost` token changed and equals exact
            // `act_raw_bytes.div_ceil(4)`, either under the allowlisted `lookup_miss`
            // workspace fix or when volatile run-length differences (PID digits
            // in temp workspace path, `timings.total_ms` digits, or 32-byte
            // unit array digits) shifted `raw_wire_bytes` across a 4-byte
            // boundary. Then assert byte-for-byte parity on raw blocks.
            let act_cost = act_cost as usize;
            let exp_cost = exp_cost as usize;
            let act_raw_bytes = actual
                .raw_wire_bytes
                .expect("raw_wire_bytes recorded for ok case");
            let exp_raw_bytes = expected
                .raw_wire_bytes
                .expect("expected raw_wire_bytes recorded for ok case");
            let exact_wire_tokens = act_raw_bytes.div_ceil(4);
            assert_eq!(
                act_cost, exact_wire_tokens,
                "case `{name}` token_cost changed ({exp_cost} -> {act_cost}) but does not equal exact wire bytes.div_ceil(4) ({exact_wire_tokens})"
            );
            if !is_lookup_miss {
                assert_eq!(
                    exp_cost,
                    exp_raw_bytes.div_ceil(4),
                    "case `{name}` baseline token_cost ({exp_cost}) did not match baseline raw_wire_bytes.div_ceil(4) ({})",
                    exp_raw_bytes.div_ceil(4)
                );
                assert_ne!(
                    act_raw_bytes, exp_raw_bytes,
                    "case `{name}` token_cost drifted ({exp_cost} -> {act_cost}) with identical raw_wire_bytes ({act_raw_bytes})"
                );
            }
            let old_tok = format!("\"token_cost\": {exp_cost}");
            let new_tok = format!("\"token_cost\": {act_cost}");
            let count = expected_blocks[0].matches(&old_tok).count();
            assert_eq!(
                count, 1,
                "case `{name}` expected exactly 1 `{old_tok}` token in frozen block 0, found {count}"
            );
            expected_blocks[0] = expected_blocks[0].replacen(&old_tok, &new_tok, 1);
            assert_eq!(
                actual_blocks, expected_blocks,
                "case `{name}` raw wire blocks drifted outside /data/token_cost"
            );
            return;
        }

        // All other cases must match 100% byte-for-byte directly against the frozen raw
        // blocks!
        assert_eq!(
            actual_blocks, expected_blocks,
            "case `{name}` raw wire blocks drifted"
        );
    }

    #[tokio::test]
    async fn v2_wire_baseline_oracle_test() {
        let fixture = on_point();
        let router = on_point_router();
        let ws = fixture.directory();

        // Prepare BM25 + mock embeddings once on the shared fixture so `by_content`
        // (text & semantic), `similar_to`, and `cluster` run deterministically
        // with zero paid calls.
        let _openrouter = MockOpenRouter::start();
        let prep_params: WorkspaceParams = serde_json::from_value(json!({
            "action": "prepare",
            "workspace": ws,
            "target": "all",
            "embed_items": true,
            "embedding_profile": VOYAGE_PROFILE,
        }))
        .expect("prepare params");
        router
            .workspace(Parameters(prep_params))
            .await
            .expect("prepare shared fixture with bm25 + mock embeddings");

        // Dedicated copies for refusal / stale-cursor / edit checks so the shared
        // fixture stays clean.
        let unprepared_copy = off_runtime(|| OnPoint::copy("t4-unprepared"));
        // Remove Cargo.toml so the default policy returns `MissingInputs` (non-Cargo
        // workspace) at `<UNCONFIGURED_ARTIFACT_ROOT>/unit-inputs/<hash>.json`
        // without static auto-planning.
        std::fs::remove_file(unprepared_copy.root().join("Cargo.toml"))
            .expect("remove Cargo.toml from unprepared copy");
        let stale_copy = off_runtime(|| OnPoint::build("t4-stale"));
        let stale_orig = stale_copy.read("crates/config/src/paths.rs");
        stale_copy.write(
            "crates/config/src/paths.rs",
            &format!("{stale_orig}\n// stale change for track 4 baseline\n"),
        );

        let recovery_copy = off_runtime(|| OnPoint::copy("t4-recovery"));
        let recovery_ws = recovery_copy.workspace();
        let recovery_artifacts = recovery_copy
            .root()
            .parent()
            .expect("parent")
            .join("artifacts");
        let journal_dir = recovery_artifacts.join(format!(
            ".rmc-journal/workspace-{:016x}-{:016x}",
            recovery_ws.identity().device(),
            recovery_ws.identity().inode()
        ));
        std::fs::create_dir_all(&journal_dir).expect("create .rmc-journal");
        std::fs::write(journal_dir.join("journal"), "rmc-journal v3\n")
            .expect("write .rmc-journal/journal");

        let busy_copy = off_runtime(|| OnPoint::copy("t4-busy"));
        let cursor_copy = off_runtime(|| OnPoint::build("t4-cursor"));

        let missing_ws = "/nonexistent/track4-baseline-missing-workspace";
        let shared_artifact_root = fixture
            .root()
            .parent()
            .expect("parent")
            .join("artifacts")
            .display()
            .to_string();
        let unprepared_dir = unprepared_copy.directory();
        let stale_dir = stale_copy.directory();
        let recovery_dir = recovery_copy.directory();
        let busy_dir = busy_copy.directory();
        let cursor_dir = cursor_copy.directory();
        let unconfigured = SearchToolRouter::with_runtime_state(
            rmc_runtime::RuntimeState::standalone(
                rmc_runtime::ArtifactRoot::open(&artifact_root_path()).unwrap(),
            )
            .unwrap(),
        );
        let unconfigured_artifact_root = artifact_root_path().display().to_string();
        let replacements: Vec<(&str, &str)> = vec![
            (ws.as_str(), "<WORKSPACE>"),
            (shared_artifact_root.as_str(), "<ARTIFACT_ROOT>"),
            (
                unconfigured_artifact_root.as_str(),
                "<UNCONFIGURED_ARTIFACT_ROOT>",
            ),
            (unprepared_dir.as_str(), "<WORKSPACE_UNPREPARED>"),
            (stale_dir.as_str(), "<WORKSPACE_STALE>"),
            (recovery_dir.as_str(), "<WORKSPACE_RECOVERY>"),
            (busy_dir.as_str(), "<WORKSPACE_BUSY>"),
            (cursor_dir.as_str(), "<WORKSPACE_CURSOR>"),
            (missing_ws, "<WORKSPACE_MISSING>"),
        ];

        let mut cases: BTreeMap<String, RecordedCase> = BTreeMap::new();

        // --- 1. All 10 `discover` modes + paging edge cases + readiness + lookup_miss
        // ---
        let discover_specs: Vec<(&str, Value)> = vec![
            (
                "discover_lookup_hit",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "config::paths::data_dir" } }
                }),
            ),
            (
                "discover_lookup_miss_bare",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "data_dir" } }
                }),
            ),
            (
                "discover_lookup_miss_missing",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "no_such_symbol_xyz" } }
                }),
            ),
            (
                "discover_by_content_text",
                json!({
                    "workspace": ws,
                    "limit": 5,
                    "request": { "mode": "by_content", "params": { "query": "data_dir", "kind": "text" } }
                }),
            ),
            (
                "discover_by_content_exact_literal",
                json!({
                    "workspace": ws,
                    "request": { "mode": "by_content", "params": { "query": "STORE_DIR_ENV", "kind": "exact_literal" } }
                }),
            ),
            (
                "discover_similar_to_lower_bound",
                json!({
                    "workspace": ws,
                    "limit": 3,
                    "request": {
                        "mode": "similar_to",
                        "params": {
                            "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                            "max_results": 3,
                            "embedding_profile": VOYAGE_PROFILE
                        }
                    }
                }),
            ),
            (
                "discover_by_signature",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_signature",
                        "params": {
                            "scope": { "crate_name": "config" },
                            "returns_type_pattern": "PathBuf"
                        }
                    }
                }),
            ),
            (
                "discover_by_attribute_hit",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_attribute",
                        "params": {
                            "pattern": "derive",
                            "scope": { "crate_name": "config" }
                        }
                    }
                }),
            ),
            (
                "discover_by_attribute_empty",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_attribute",
                        "params": {
                            "pattern": "async_trait",
                            "scope": { "crate_name": "transport" }
                        }
                    }
                }),
            ),
            (
                "discover_similar_to",
                json!({
                    "workspace": ws,
                    "limit": 5,
                    "request": {
                        "mode": "similar_to",
                        "params": {
                            "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                            "threshold": 0.5,
                            "embedding_profile": VOYAGE_PROFILE
                        }
                    }
                }),
            ),
            (
                "discover_cluster",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "cluster",
                        "params": {
                            "substrate": "functions",
                            "include_trivial_kinds": true,
                            "scope": { "crate_name": "coord_tools" },
                            "embedding_profile": VOYAGE_PROFILE
                        }
                    }
                }),
            ),
            (
                "discover_list_contents",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "list_contents",
                        "params": {
                            "target": { "qualified_name": "config" },
                            "recursive": true
                        }
                    }
                }),
            ),
            (
                "discover_paging_limit_zero",
                json!({
                    "workspace": ws,
                    "limit": 0,
                    "request": {
                        "mode": "list_contents",
                        "params": {
                            "target": { "qualified_name": "config" },
                            "recursive": true
                        }
                    }
                }),
            ),
            (
                "discover_paging_offset",
                json!({
                    "workspace": ws,
                    "limit": 2,
                    "offset": 1,
                    "request": {
                        "mode": "list_contents",
                        "params": {
                            "target": { "qualified_name": "config" },
                            "recursive": true
                        }
                    }
                }),
            ),
            (
                "discover_structural_dead_pub",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural",
                        "params": {
                            "role": "dead_pub",
                            "scope": { "crate_name": "config" }
                        }
                    }
                }),
            ),
            (
                "discover_structural_missing_docs",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural",
                        "params": {
                            "role": "missing_docs",
                            "scope": { "crate_name": "config" }
                        }
                    }
                }),
            ),
            (
                "discover_structural_summary_crate_edges",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": {
                            "role": "crate_edges",
                            "include_symbols": true
                        }
                    }
                }),
            ),
            (
                "discover_structural_summary_crate_metrics",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": {
                            "role": "crate_metrics"
                        }
                    }
                }),
            ),
            (
                "discover_structural_summary_forbidden",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": {
                            "role": "forbidden_dependencies",
                            "rules": [{ "consumer": "agent", "producer": "config" }]
                        }
                    }
                }),
            ),
            (
                "discover_workspace_overview_readiness",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "workspace_overview",
                        "params": {
                            "include_readiness": true,
                            "include_metrics": true
                        }
                    }
                }),
            ),
        ];

        for (name, args) in discover_specs {
            let res = call_read(&router, "discover", args).await;
            let rec = record_result("discover", res, &replacements);
            assert_eq!(
                rec.kind, "ok",
                "discover case `{name}` should succeed: {rec:#?}"
            );
            cases.insert(name.to_owned(), rec);
        }

        // Spot-check critical v2 invariants on discover baseline cases.
        let miss = cases["discover_lookup_miss_bare"]
            .parsed_json
            .as_ref()
            .unwrap();
        assert_eq!(
            miss.pointer("/diagnostics/0/next_step/arguments/workspace"),
            Some(&json!("<WORKSPACE>")),
            "lookup_miss must preserve /diagnostics/0/next_step with workspace: {miss:#}"
        );
        let overview = cases["discover_workspace_overview_readiness"]
            .parsed_json
            .as_ref()
            .unwrap();
        assert!(
            overview.pointer("/data/readiness").is_some(),
            "workspace_overview(include_readiness: true) must preserve /data/readiness: {overview:#}"
        );
        let lim0 = cases["discover_paging_limit_zero"]
            .parsed_json
            .as_ref()
            .unwrap();
        assert_eq!(lim0.pointer("/page/limit"), Some(&json!(0)), "{lim0:#}");
        assert_eq!(
            lim0.pointer("/page/has_more"),
            Some(&json!(false)),
            "{lim0:#}"
        );
        assert!(lim0.pointer("/page/next_offset").is_none(), "{lim0:#}");
        assert!(lim0.pointer("/page/next_cursor").is_none(), "{lim0:#}");
        let off = cases["discover_paging_offset"]
            .parsed_json
            .as_ref()
            .unwrap();
        assert_eq!(off.pointer("/page/offset"), Some(&json!(1)), "{off:#}");
        assert_eq!(off.pointer("/page/next_offset"), Some(&json!(3)), "{off:#}");
        let lb = cases["discover_similar_to_lower_bound"]
            .parsed_json
            .as_ref()
            .unwrap();
        assert_eq!(
            lb.pointer("/page/total_is_lower_bound"),
            Some(&json!(true)),
            "{lb:#}"
        );

        // --- 2. All 5 `observe` lenses (+ exports, coverage, body window, show_callers
        // page 2) ---
        let observe_specs: Vec<(&str, Value)> = vec![
            (
                "observe_goto",
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "qualified_name": "config::paths::data_dir" } }
                }),
            ),
            (
                "observe_goto_inspect_coverage",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "goto",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "detail": "inspect",
                            "include_coverage": true
                        }
                    }
                }),
            ),
            (
                "observe_goto_module_exports",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "goto",
                        "params": {
                            "qualified_name": "agent",
                            "detail": "inspect"
                        }
                    }
                }),
            ),
            (
                "observe_zoom",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "zoom",
                        "params": {
                            "direction": "in",
                            "qualified_name": "config::paths"
                        }
                    }
                }),
            ),
            (
                "observe_show_body",
                json!({
                    "workspace": ws,
                    "request": { "lens": "show_body", "params": { "qualified_name": "config::paths::data_dir" } }
                }),
            ),
            (
                "observe_show_body_window",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "show_body",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "line_offset": 0,
                            "line_limit": 3
                        }
                    }
                }),
            ),
            (
                "observe_follow_trail",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "agent::RuntimeAgentConfig",
                            "steps": [{ "step": "follow_trail", "kind": "re_export_chain" }]
                        }
                    }
                }),
            ),
        ];

        for (name, args) in observe_specs {
            let res = call_read(&router, "observe", args).await;
            let rec = record_result("observe", res, &replacements);
            assert_eq!(
                rec.kind, "ok",
                "observe case `{name}` should succeed: {rec:#?}"
            );
            cases.insert(name.to_owned(), rec);
        }

        // show_callers page 1 & page 2 (verify caller.target_kind and second page
        // `list: "callers"`).
        let callers_p1_raw = call_read(
            &router,
            "observe",
            json!({
                "workspace": ws,
                "request": {
                    "lens": "show_callers",
                    "params": {
                        "qualified_name": "config::paths::data_dir",
                        "list": "callers",
                        "limit": 1
                    }
                }
            }),
        )
        .await;
        let callers_p1_cursor = callers_p1_raw
            .as_ref()
            .ok()
            .and_then(|r| serde_json::from_str::<Value>(&text_blocks(r)[0]).ok())
            .and_then(|v| {
                v.pointer("/page/next_cursor")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let callers_p1_rec = record_result("observe", callers_p1_raw, &replacements);
        assert_eq!(callers_p1_rec.kind, "ok", "{callers_p1_rec:#?}");
        let p1_json = callers_p1_rec.parsed_json.as_ref().unwrap();
        assert!(
            p1_json
                .pointer("/data/callgraph/callers/0/caller/target_kind")
                .is_some(),
            "show_callers must preserve caller.target_kind: {p1_json:#}"
        );
        cases.insert("observe_show_callers_page1".to_owned(), callers_p1_rec);

        let callers_p2_args = if let Some(cursor) = callers_p1_cursor {
            json!({
                "workspace": ws,
                "request": {
                    "lens": "show_callers",
                    "params": {
                        "cursor": cursor
                    }
                }
            })
        } else {
            json!({
                "workspace": ws,
                "request": {
                    "lens": "show_callers",
                    "params": {
                        "qualified_name": "config::paths::data_dir",
                        "list": "callers",
                        "offset": 1,
                        "limit": 1
                    }
                }
            })
        };
        let callers_p2_rec = record_result(
            "observe",
            call_read(&router, "observe", callers_p2_args).await,
            &replacements,
        );
        assert_eq!(callers_p2_rec.kind, "ok", "{callers_p2_rec:#?}");
        assert_eq!(
            callers_p2_rec
                .parsed_json
                .as_ref()
                .unwrap()
                .pointer("/page/list"),
            Some(&json!("callers")),
            "{callers_p2_rec:#?}"
        );
        cases.insert("observe_show_callers_page2".to_owned(), callers_p2_rec);

        // --- 3. Refusals (setup / stale / recovery / busy) ---
        let rec_setup = record_result(
            "discover",
            call_read(
                &unconfigured,
                "discover",
                json!({
                    "workspace": unprepared_copy.directory(),
                    "request": { "mode": "lookup", "params": { "name": "config::paths::data_dir" } }
                }),
            )
            .await,
            &replacements,
        );
        assert_eq!(rec_setup.kind, "ok", "{rec_setup:#?}");
        assert_eq!(
            rec_setup
                .parsed_json
                .as_ref()
                .unwrap()
                .pointer("/status/answered"),
            Some(&json!(false))
        );
        cases.insert("refusal_discover_requires_hypergraph".to_owned(), rec_setup);

        let stale_router = SearchToolRouter::with_runtime_state(stale_copy.runtime().clone());
        let rec_stale = record_result(
            "observe",
            call_read(
                &stale_router,
                "observe",
                json!({
                    "workspace": stale_copy.directory(),
                    "request": {
                        "lens": "goto",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "allow_stale_snapshot": true
                        }
                    }
                }),
            )
            .await,
            &replacements,
        );
        assert_eq!(rec_stale.kind, "ok", "{rec_stale:#?}");
        cases.insert("refusal_observe_stale_answer".to_owned(), rec_stale);

        let recovery_router = SearchToolRouter::with_runtime_state(recovery_copy.runtime().clone());
        let rec_recovery = record_result(
            "discover",
            call_read(
                &recovery_router,
                "discover",
                json!({
                    "workspace": recovery_copy.directory(),
                    "request": { "mode": "lookup", "params": { "name": "config::paths::data_dir" } }
                }),
            )
            .await,
            &replacements,
        );
        assert_eq!(rec_recovery.kind, "ok", "{rec_recovery:#?}");
        assert_eq!(
            rec_recovery
                .parsed_json
                .as_ref()
                .unwrap()
                .pointer("/diagnostics/0/kind"),
            Some(&json!("recovery_required"))
        );
        cases.insert(
            "refusal_discover_recovery_required".to_owned(),
            rec_recovery,
        );

        let busy_router = SearchToolRouter::with_runtime_state(busy_copy.runtime().clone());
        let held_lease = rmc_graph_store::WorkspaceEditLease::acquire(
            busy_copy.runtime().artifact_root(),
            &busy_copy.workspace(),
        )
        .expect("acquire edit lease for busy refusal");
        let rec_busy = record_result(
            "discover",
            call_read(
                &busy_router,
                "discover",
                json!({
                    "workspace": busy_copy.directory(),
                    "request": { "mode": "lookup", "params": { "name": "config::paths::data_dir" } }
                }),
            )
            .await,
            &replacements,
        );
        drop(held_lease);
        assert_eq!(rec_busy.kind, "ok", "{rec_busy:#?}");
        assert_eq!(
            rec_busy
                .parsed_json
                .as_ref()
                .unwrap()
                .pointer("/diagnostics/0/kind"),
            Some(&json!("workspace_session_busy"))
        );
        cases.insert("refusal_discover_workspace_busy".to_owned(), rec_busy);

        // --- 4. RPC Error Categories ---
        // Build a valid cursor on `cursor_copy`, then rebuild `cursor_copy` to trigger
        // `cursor_stale`.
        let cursor_router = SearchToolRouter::with_runtime_state(cursor_copy.runtime().clone());
        let cursor_p1 = call_read(
            &cursor_router,
            "discover",
            json!({
                "workspace": cursor_copy.directory(),
                "limit": 1,
                "request": {
                    "mode": "list_contents",
                    "params": { "target": { "qualified_name": "config" }, "recursive": true }
                }
            }),
        )
        .await
        .expect("page 1 for cursor_stale");
        let old_cursor = serde_json::from_str::<Value>(&text_blocks(&cursor_p1)[0])
            .expect("page 1 json")
            .pointer("/page/next_cursor")
            .and_then(Value::as_str)
            .expect("next_cursor for cursor_stale")
            .to_owned();
        let cursor_orig = cursor_copy.read("crates/config/src/paths.rs");
        cursor_copy.write(
            "crates/config/src/paths.rs",
            &format!("{cursor_orig}\n// bump snapshot for cursor_stale\n"),
        );
        off_runtime(|| cursor_copy.publish());

        let error_specs: Vec<(&str, &str, &SearchToolRouter, Value)> = vec![
            (
                "error_discover_unknown_field",
                "discover",
                &router,
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "foo", "bogus_field": 1 } }
                }),
            ),
            (
                "error_discover_missing_field",
                "discover",
                &router,
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": {} }
                }),
            ),
            (
                "error_discover_unknown_value",
                "discover",
                &router,
                json!({
                    "workspace": ws,
                    "request": { "mode": "bogus_mode", "params": {} }
                }),
            ),
            (
                "error_discover_conflicting_fields",
                "discover",
                &router,
                json!({
                    "workspace": ws,
                    "cursor": "abc",
                    "offset": 1,
                    "request": { "mode": "list_contents", "params": { "target": { "qualified_name": "config" } } }
                }),
            ),
            (
                "error_discover_option_not_applicable",
                "discover",
                &router,
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": {
                            "role": "crate_metrics",
                            "symbol_limit": 5
                        }
                    }
                }),
            ),
            (
                "error_discover_cursor_invalid",
                "discover",
                &router,
                json!({
                    "workspace": ws,
                    "cursor": "not-a-valid-cursor",
                    "request": { "mode": "list_contents", "params": { "target": { "qualified_name": "config" } } }
                }),
            ),
            (
                "error_discover_cursor_stale",
                "discover",
                &cursor_router,
                json!({
                    "workspace": cursor_copy.directory(),
                    "cursor": old_cursor,
                    "request": {
                        "mode": "list_contents",
                        "params": { "target": { "qualified_name": "config" }, "recursive": true }
                    }
                }),
            ),
            (
                "error_discover_unknown_crate",
                "discover",
                &router,
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_attribute",
                        "params": {
                            "pattern": "derive",
                            "scope": { "crate_name": "no_such_crate" }
                        }
                    }
                }),
            ),
            (
                "error_observe_unresolved_name",
                "observe",
                &router,
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "qualified_name": "no_such_crate::missing" } }
                }),
            ),
            (
                "error_observe_view_too_large",
                "observe",
                &router,
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "show_body",
                        "params": { "qualified_name": "config::paths::data_dir", "budget": 1 }
                    }
                }),
            ),
            (
                "error_discover_workspace_not_found",
                "discover",
                &router,
                json!({
                    "workspace": missing_ws,
                    "request": { "mode": "lookup", "params": { "name": "config::paths::data_dir" } }
                }),
            ),
        ];

        for (name, tool, target_router, args) in error_specs {
            let res = call_read(target_router, tool, args).await;
            let rec = record_result(tool, res, &replacements);
            assert_eq!(
                rec.kind, "err",
                "error case `{name}` should return Err: {rec:#?}"
            );
            cases.insert(name.to_owned(), rec);
        }

        // --- 5. Non-v2 v1 tools (0-byte change proof!) ---
        let ws_read_params: WorkspaceParams = serde_json::from_value(json!({
            "action": "read",
            "workspace": ws,
            "path": "crates/config/src/paths.rs",
            "range": { "mode": "lines", "start_line": 1, "end_line": 3 }
        }))
        .expect("workspace read params");
        cases.insert(
            "v1_workspace_read".to_owned(),
            record_result(
                "workspace",
                router.workspace(Parameters(ws_read_params)).await,
                &replacements,
            ),
        );

        let ws_status_params: WorkspaceParams = serde_json::from_value(json!({
            "action": "status",
            "workspace": ws
        }))
        .expect("workspace status params");
        cases.insert(
            "v1_workspace_status".to_owned(),
            record_result(
                "workspace",
                router.workspace(Parameters(ws_status_params)).await,
                &replacements,
            ),
        );

        let codemap_params: BuildCodemapParams = serde_json::from_value(json!({
            "workspace": ws,
            "seed_qualified_names": ["coding_agent::store_dir"],
            "depth": 1,
            "max_incoming_per_node": 64
        }))
        .expect("codemap params");
        cases.insert(
            "v1_build_codemap".to_owned(),
            record_result(
                "build_codemap",
                router.build_codemap(Parameters(codemap_params)).await,
                &replacements,
            ),
        );

        let codemap_err_params: BuildCodemapParams = serde_json::from_value(json!({
            "workspace": missing_ws,
            "seed_qualified_names": ["config::paths::data_dir"]
        }))
        .expect("codemap err params");
        cases.insert(
            "v1_build_codemap_error".to_owned(),
            record_result(
                "build_codemap",
                router.build_codemap(Parameters(codemap_err_params)).await,
                &replacements,
            ),
        );

        let schema_res = router
            .tool_schema(Parameters(ToolSchemaParams {
                name: "discover".to_owned(),
            }))
            .await;
        cases.insert(
            "v1_tool_schema".to_owned(),
            record_result("tool_schema", schema_res, &replacements),
        );

        #[cfg(feature = "rust-edit")]
        {
            let sim_params: rmc_tools_lifecycle::edit_params::SimulateEditParams =
                serde_json::from_value(json!({
                    "workspace": ws,
                    "delete_cascade": {
                        "target": { "kind": "qualified", "path": "config::paths::data_dir" }
                    }
                }))
                .expect("simulate params");
            cases.insert(
                "v1_simulate_dry_check".to_owned(),
                record_result(
                    "simulate",
                    router.simulate(Parameters(sim_params)).await,
                    &replacements,
                ),
            );

            let act_params: rmc_tools_lifecycle::edit_params::ActEditParams =
                serde_json::from_value(json!({
                    "workspace": ws,
                    "action": "recover"
                }))
                .expect("act recover params");
            cases.insert(
                "v1_act_recover".to_owned(),
                record_result(
                    "act",
                    router.act(Parameters(act_params)).await,
                    &replacements,
                ),
            );
        }

        let path = baseline_path();
        let update_mode = std::env::var("UPDATE_TRACK4_BASELINE").as_deref() == Ok("1");
        if update_mode {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create baseline dir");
            }
            let frozen = FrozenBaseline { version: 1, cases };
            let text = serde_json::to_string_pretty(&frozen).expect("serialize baseline");
            std::fs::write(&path, text).expect("write frozen wire baseline");
            eprintln!(
                "Captured {} Track 4 wire baseline cases to {}",
                frozen.cases.len(),
                path.display()
            );
            return;
        }
        assert!(
            path.exists(),
            "frozen Track 4 wire baseline missing at {} (fail closed; set UPDATE_TRACK4_BASELINE=1 only to intentionally regenerate)",
            path.display()
        );

        let frozen_text = std::fs::read_to_string(&path).expect("read frozen wire baseline");
        let frozen: FrozenBaseline =
            serde_json::from_str(&frozen_text).expect("parse frozen wire baseline");

        // Compare every case present in the current build's feature set, collecting all
        // failures so every mismatch is reported in one pass.
        let mut failures: Vec<String> = Vec::new();
        for (name, actual) in &cases {
            if let Some(expected) = frozen.cases.get(name) {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    assert_case_matches_baseline(name, expected, actual);
                }));
                if let Err(payload) = res {
                    let msg = payload
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                        .unwrap_or_else(|| "panic".to_owned());
                    failures.push(format!("[{name}] {msg}"));
                }
            } else {
                failures.push(format!(
                    "[{name}] missing from frozen baseline {}",
                    path.display()
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "{} baseline case(s) drifted:\n{}",
            failures.len(),
            failures.join("\n---\n")
        );
        // Under default features, every non-edit frozen case must still be exercised.
        for name in frozen.cases.keys() {
            let edit_only = name == "v1_simulate_dry_check" || name == "v1_act_recover";
            if !edit_only {
                assert!(
                    cases.contains_key(name),
                    "frozen baseline case `{name}` was not executed"
                );
            }
        }
    }

    /// Track 4 Slice 3 secondary idempotency check: every `discover` mode (all
    /// 10 modes, including `workspace_overview` detail=full +
    /// include_readiness, `lookup_miss`, `structural_summary` variants,
    /// `structural` variants, `similar_to`, `cluster`, `by_content`,
    /// `by_signature`, `by_attribute`, `list_contents`, and paging edge cases)
    /// must emit native envelope-v2 JSON directly from `discover_typed` so that
    /// running `wire_shape::shape_payload("discover", Some(&ws), &mut
    /// payload)` after `drop_null_members` is a pure no-op (`shaped ==
    /// raw`).
    #[tokio::test]
    async fn wire_shape_secondary_idempotency_discover_check() {
        let fixture = on_point();
        let router = on_point_router();
        let ws = fixture.directory();
        let _mock = MockOpenRouter::start();
        let reset_params: WorkspaceParams = serde_json::from_value(json!({
            "action": "reset",
            "workspace": ws,
            "scope": "search_cache_only",
        }))
        .expect("reset params");
        router
            .workspace(Parameters(reset_params))
            .await
            .expect("clear cached embedding generator before new mock server");
        let prep_params: WorkspaceParams = serde_json::from_value(json!({
            "action": "prepare",
            "workspace": ws,
            "target": "all",
            "embed_items": true,
            "embedding_profile": VOYAGE_PROFILE,
        }))
        .expect("prepare params");
        router
            .workspace(Parameters(prep_params))
            .await
            .expect("prepare shared fixture with bm25 + mock embeddings");

        let specs: Vec<(&str, Value)> = vec![
            (
                "lookup_hit",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "config::paths::data_dir" } }
                }),
            ),
            (
                "lookup_miss_bare",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "data_dir" } }
                }),
            ),
            (
                "lookup_crate",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "store", "kind": "crate" } }
                }),
            ),
            (
                "by_content_text",
                json!({
                    "workspace": ws,
                    "limit": 5,
                    "request": { "mode": "by_content", "params": { "query": "data_dir", "kind": "text" } }
                }),
            ),
            (
                "by_content_exact_literal",
                json!({
                    "workspace": ws,
                    "limit": 5,
                    "request": { "mode": "by_content", "params": { "query": "STORE_DIR_ENV", "kind": "exact_literal" } }
                }),
            ),
            (
                "by_content_semantic",
                json!({
                    "workspace": ws,
                    "limit": 5,
                    "request": {
                        "mode": "by_content",
                        "params": { "query": "data_dir", "kind": "semantic", "embedding_profile": VOYAGE_PROFILE }
                    }
                }),
            ),
            (
                "by_signature",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_signature",
                        "params": { "scope": { "crate_name": "config" }, "returns_type_pattern": "PathBuf" }
                    }
                }),
            ),
            (
                "by_attribute",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_attribute",
                        "params": { "pattern": "derive", "scope": { "crate_name": "config" } }
                    }
                }),
            ),
            (
                "similar_to",
                json!({
                    "workspace": ws,
                    "limit": 5,
                    "request": {
                        "mode": "similar_to",
                        "params": {
                            "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                            "threshold": 0.5,
                            "embedding_profile": VOYAGE_PROFILE
                        }
                    }
                }),
            ),
            (
                "similar_to_lower_bound",
                json!({
                    "workspace": ws,
                    "limit": 3,
                    "request": {
                        "mode": "similar_to",
                        "params": {
                            "anchor": { "qualified_name": "coord_tools::requests::CoordShutdownAgent::new" },
                            "max_results": 3,
                            "embedding_profile": VOYAGE_PROFILE
                        }
                    }
                }),
            ),
            (
                "cluster_clusters",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "cluster",
                        "params": {
                            "substrate": "functions",
                            "include_trivial_kinds": true,
                            "scope": { "crate_name": "coord_tools" },
                            "embedding_profile": VOYAGE_PROFILE
                        }
                    }
                }),
            ),
            (
                "cluster_pairs",
                json!({
                    "workspace": ws,
                    "limit": 5,
                    "request": {
                        "mode": "cluster",
                        "params": {
                            "substrate": "items",
                            "output_mode": "pairs",
                            "embedding_profile": VOYAGE_PROFILE
                        }
                    }
                }),
            ),
            (
                "list_contents",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "list_contents",
                        "params": { "target": { "qualified_name": "config" }, "recursive": true }
                    }
                }),
            ),
            (
                "paging_limit_zero",
                json!({
                    "workspace": ws,
                    "limit": 0,
                    "request": {
                        "mode": "list_contents",
                        "params": { "target": { "qualified_name": "config" }, "recursive": true }
                    }
                }),
            ),
            (
                "paging_offset",
                json!({
                    "workspace": ws,
                    "limit": 2,
                    "offset": 1,
                    "request": {
                        "mode": "list_contents",
                        "params": { "target": { "qualified_name": "config" }, "recursive": true }
                    }
                }),
            ),
            (
                "structural_dead_pub",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural",
                        "params": { "role": "dead_pub", "scope": { "crate_name": "config" } }
                    }
                }),
            ),
            (
                "structural_missing_docs",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural",
                        "params": { "role": "missing_docs", "scope": { "crate_name": "config" } }
                    }
                }),
            ),
            (
                "structural_unsafe",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural",
                        "params": { "role": "unsafe" }
                    }
                }),
            ),
            (
                "structural_summary_crate_edges",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": { "role": "crate_edges", "include_symbols": true }
                    }
                }),
            ),
            (
                "structural_summary_crate_metrics",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": { "role": "crate_metrics" }
                    }
                }),
            ),
            (
                "structural_summary_forbidden",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": {
                            "role": "forbidden_dependencies",
                            "rules": [{ "consumer": "agent", "producer": "config" }]
                        }
                    }
                }),
            ),
            (
                "structural_summary_name_collisions",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": { "role": "name_collisions" }
                    }
                }),
            ),
            (
                "structural_summary_dead_pub_report",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": { "role": "dead_pub_report" }
                    }
                }),
            ),
            (
                "workspace_overview_readiness_full",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "workspace_overview",
                        "params": {
                            "detail": "full",
                            "include_readiness": true,
                            "include_metrics": true
                        }
                    }
                }),
            ),
        ];

        let forbidden_v1_pointers = [
            "/schema_version",
            "/request_kind",
            "/data/list_meta",
            "/data/pagination",
            "/data/status_facts",
            "/data/next_cursor",
            "/diagnostics/0/suggested_request",
            "/diagnostics/0/setup_action",
        ];

        for (name, args) in specs {
            let map = args.as_object().expect("args object").clone();
            let params = rmc_tools_params_request::parse_discover_params_v2(map)
                .unwrap_or_else(|e| panic!("parse_discover_params_v2 failed for `{name}`: {e:?}"));
            let result = router
                .discover_typed(params)
                .await
                .unwrap_or_else(|e| panic!("discover_typed failed for `{name}`: {e:?}"));
            let blocks = text_blocks(&result);
            assert_eq!(blocks.len(), 1, "discover `{name}` must emit 1 JSON block");
            let wire_bytes: usize = blocks.iter().map(String::len).sum();
            let env: Value = serde_json::from_str(&blocks[0])
                .unwrap_or_else(|e| panic!("invalid JSON for `{name}`: {e}"));
            assert_eq!(env.pointer("/v"), Some(&json!(2)), "discover `{name}` v");
            assert!(
                env.pointer("/status/answered")
                    .and_then(Value::as_bool)
                    .is_some()
                    && env
                        .pointer("/status/complete")
                        .and_then(Value::as_bool)
                        .is_some()
                    && env
                        .pointer("/status/exhaustive")
                        .and_then(Value::as_bool)
                        .is_some(),
                "discover `{name}` must have 3 boolean status facts: {env}"
            );
            for ptr in forbidden_v1_pointers {
                assert!(
                    env.pointer(ptr).is_none(),
                    "discover `{name}` leaked legacy v1 pointer `{ptr}`: {env}"
                );
            }
            if let Some(cost) = env.pointer("/data/token_cost").and_then(Value::as_u64) {
                assert_eq!(
                    cost as usize,
                    wire_bytes.div_ceil(4),
                    "discover `{name}` token_cost must equal actual wire bytes / 4"
                );
            }
            if name == "lookup_miss_bare" {
                assert_eq!(
                    env.pointer("/diagnostics/0/next_step/arguments/workspace")
                        .and_then(Value::as_str),
                    Some(ws.as_str()),
                    "lookup_miss_bare must populate next_step.arguments.workspace before finalization"
                );
            }
            if name == "workspace_overview_readiness_full" {
                assert!(
                    env.pointer("/data/readiness").is_some(),
                    "workspace_overview_readiness_full must expose /data/readiness"
                );
            }
        }
    }

    /// Track 4 Slice 6 permanent exact-path envelope-v2 contract test for
    /// `observe`: every `observe` lens (all 5 lenses plus exports, map
    /// pane, call trees, coverage, body/call/trail paging, and multi-step
    /// trails) must emit finalized native envelope-v2 output directly from
    /// `observe_typed` with zero router reshaping, zero legacy v1 paths,
    /// preserved Cargo `target_kind`, and exact `token_cost ==
    /// sent_bytes.div_ceil(4)`.
    #[tokio::test]
    async fn wire_shape_secondary_idempotency_observe_check() {
        let fixture = on_point();
        let router = on_point_router();
        let ws = fixture.directory();
        let specs: Vec<(&str, Value)> = vec![
            (
                "goto_item",
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "qualified_name": "config::paths::data_dir" } }
                }),
            ),
            (
                "goto_module_exports_map_pane",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "goto",
                        "params": {
                            "qualified_name": "config",
                            "include_map_pane": true,
                            "include_coverage": true
                        }
                    }
                }),
            ),
            (
                "goto_module_exports_omitted",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "goto",
                        "params": {
                            "qualified_name": "config",
                            "include_exports": false
                        }
                    }
                }),
            ),
            (
                "goto_file",
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "file": "crates/config/src/paths.rs" } }
                }),
            ),
            (
                "zoom_in_crate",
                json!({
                    "workspace": ws,
                    "request": { "lens": "zoom", "params": { "qualified_name": "config", "direction": "in" } }
                }),
            ),
            (
                "zoom_out_item",
                json!({
                    "workspace": ws,
                    "request": { "lens": "zoom", "params": { "qualified_name": "config::paths::data_dir", "direction": "out" } }
                }),
            ),
            (
                "show_body_full",
                json!({
                    "workspace": ws,
                    "request": { "lens": "show_body", "params": { "qualified_name": "config::paths::data_dir" } }
                }),
            ),
            (
                "show_body_paged",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "show_body",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "line_offset": 0,
                            "line_limit": 2
                        }
                    }
                }),
            ),
            (
                "show_callers_default",
                json!({
                    "workspace": ws,
                    "request": { "lens": "show_callers", "params": { "qualified_name": "config::paths::data_dir" } }
                }),
            ),
            (
                "show_callers_trees_debug",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "show_callers",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "include_call_trees": true,
                            "detail": "debug"
                        }
                    }
                }),
            ),
            (
                "show_callers_paged_callers",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "show_callers",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "list": "callers",
                            "offset": 0,
                            "limit": 1
                        }
                    }
                }),
            ),
            (
                "follow_trail_re_export_chain",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "steps": [{ "step": "follow_trail", "kind": "re_export_chain" }]
                        }
                    }
                }),
            ),
            (
                "follow_trail_callers_and_references",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "steps": [
                                { "step": "follow_trail", "kind": "callers" },
                                { "step": "follow_trail", "kind": "references" }
                            ]
                        }
                    }
                }),
            ),
            (
                "follow_trail_references_grouped",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "steps": [{ "step": "follow_trail", "kind": "references", "group_by_module": true }]
                        }
                    }
                }),
            ),
            (
                "follow_trail_importers",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "steps": [{ "step": "follow_trail", "kind": "importers" }]
                        }
                    }
                }),
            ),
            (
                "follow_trail_dependencies",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "store",
                            "steps": [{ "step": "follow_trail", "kind": "dependencies" }]
                        }
                    }
                }),
            ),
            (
                "follow_trail_paged",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "steps": [{ "step": "follow_trail", "kind": "callers" }],
                            "offset": 0,
                            "limit": 1
                        }
                    }
                }),
            ),
        ];

        let forbidden_v1_pointers = [
            "/schema_version",
            "/request_kind",
            "/data/list_meta",
            "/data/pagination",
            "/data/status_facts",
            "/data/body/pagination",
            "/data/callgraph/callers_pagination",
            "/data/callgraph/callees_pagination",
            "/data/exports_pagination",
            "/data/trail_pagination",
        ];

        for (name, args) in specs {
            let map = args.as_object().expect("args object").clone();
            let params = rmc_tools_params_request::parse_observe_params_v2(map)
                .unwrap_or_else(|e| panic!("parse_observe_params_v2 failed for `{name}`: {e:?}"));
            let result = router
                .observe_typed(params)
                .await
                .unwrap_or_else(|e| panic!("observe_typed failed for `{name}`: {e:?}"));
            let blocks = text_blocks(&result);
            assert!(
                !blocks.is_empty(),
                "observe `{name}` must emit content blocks"
            );
            let wire_bytes: usize = blocks.iter().map(String::len).sum();
            let env: Value = serde_json::from_str(&blocks[0])
                .unwrap_or_else(|e| panic!("invalid JSON for `{name}`: {e}"));
            assert_eq!(env.pointer("/v"), Some(&json!(2)), "observe `{name}` v");
            assert!(
                env.pointer("/status/answered")
                    .and_then(Value::as_bool)
                    .is_some()
                    && env
                        .pointer("/status/complete")
                        .and_then(Value::as_bool)
                        .is_some()
                    && env
                        .pointer("/status/exhaustive")
                        .and_then(Value::as_bool)
                        .is_some(),
                "observe `{name}` must have 3 boolean status facts: {env}"
            );
            for ptr in forbidden_v1_pointers {
                assert!(
                    env.pointer(ptr).is_none(),
                    "observe `{name}` leaked legacy v1 pointer `{ptr}`: {env}"
                );
            }
            let cost = env
                .pointer("/data/token_cost")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| panic!("observe `{name}` missing /data/token_cost"));
            assert_eq!(
                cost as usize,
                wire_bytes.div_ceil(4),
                "observe `{name}` token_cost must equal actual wire bytes / 4"
            );
            if name == "show_body_full" {
                assert!(
                    blocks.len() >= 2,
                    "show_body_full must extract source text into a trailing plain-text block"
                );
            }
            if name == "show_callers_default" {
                if let Some(callers) = env
                    .pointer("/data/callgraph/callers")
                    .and_then(Value::as_array)
                    && !callers.is_empty()
                {
                    assert!(
                        callers
                            .iter()
                            .any(|row| row.pointer("/caller/target_kind").is_some()),
                        "show_callers_default must preserve Cargo caller.target_kind"
                    );
                }
            }
            if name == "show_callers_paged_callers" || name == "follow_trail_paged" {
                assert!(
                    env.pointer("/page/list").is_some(),
                    "observe `{name}` must hoist paged list into top-level /page"
                );
            }
        }
    }

    /// Track 4 Slice 6 permanent direct v2 error contract test: every
    /// `discover` and `observe` error category (parse, cursor, navigation,
    /// validation, internal) must emit direct structured v2 `data` (`kind`,
    /// `field`, and validated `fix` where applicable) with zero
    /// router post-shaping.
    #[tokio::test]
    async fn wire_errors_direct_v2_witness() {
        let fixture = on_point();
        let router = on_point_router();
        let ws = fixture.directory();

        let assert_v2_error = |label: &str, tool: &str, raw_err: McpError| {
            assert!(
                rmc_tools_common::wire_errors::is_v2_error(&raw_err),
                "direct v2 error `{label}` missing kind/field: {:?}",
                raw_err.data
            );
            let data = raw_err
                .data
                .as_ref()
                .and_then(Value::as_object)
                .expect("v2 error data object");
            let kind = data.get("kind").and_then(Value::as_str).expect("kind");
            let field = data.get("field").and_then(Value::as_str).expect("field");
            assert!(!kind.is_empty(), "`{label}` empty kind");
            assert!(!field.is_empty(), "`{label}` empty field");
            if let Some(fix) = data.get("fix") {
                assert!(
                    rmc_tools_params_request::fix_parses(tool, fix),
                    "direct v2 error `{label}` emitted unparseable fix: {fix}"
                );
            }
            if label == "discover_cursor_stale_v1" {
                assert_eq!(kind, "cursor_stale");
                assert_eq!(field, "cursor");
                assert!(
                    data.get("fix").is_some(),
                    "discover_cursor_stale_v1 must carry direct runnable fix"
                );
            }
            if label == "observe_step_depth_zero_indexed" {
                assert_eq!(field, "request.params.steps[1].depth");
            }
        };

        // 1. Parse errors (`parse_discover_params_v2` / `parse_observe_params_v2`)
        let parse_cases: Vec<(&str, &str, Value)> = vec![
            (
                "discover_unknown_field",
                "discover",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": { "name": "foo", "bogus_field": 1 } }
                }),
            ),
            (
                "discover_missing_field",
                "discover",
                json!({
                    "workspace": ws,
                    "request": { "mode": "lookup", "params": {} }
                }),
            ),
            (
                "discover_unknown_mode",
                "discover",
                json!({
                    "workspace": ws,
                    "request": { "mode": "bogus_mode", "params": {} }
                }),
            ),
            (
                "observe_unknown_lens",
                "observe",
                json!({
                    "workspace": ws,
                    "request": { "lens": "bogus_lens", "params": {} }
                }),
            ),
            (
                "observe_unknown_field",
                "observe",
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "qualified_name": "config", "bogus_opt": true } }
                }),
            ),
        ];
        for (label, tool, args) in parse_cases {
            let map = args.as_object().expect("args object").clone();
            let err = match tool {
                "discover" => rmc_tools_params_request::parse_discover_params_v2(map)
                    .expect_err("expected discover parse error"),
                "observe" => rmc_tools_params_request::parse_observe_params_v2(map)
                    .expect_err("expected observe parse error"),
                _ => unreachable!(),
            };
            assert_v2_error(label, tool, err);
        }

        // 2. Discover execution/cursor/validation errors
        let discover_exec_cases: Vec<(&str, Value)> = vec![
            (
                "discover_cursor_invalid",
                json!({
                    "workspace": ws,
                    "cursor": "not-a-valid-cursor",
                    "request": {
                        "mode": "list_contents",
                        "params": { "target": { "qualified_name": "config" }, "recursive": true }
                    }
                }),
            ),
            (
                "discover_cursor_conflict",
                json!({
                    "workspace": ws,
                    "cursor": "discover-v2.e30.0000000000000000",
                    "offset": 1,
                    "request": {
                        "mode": "list_contents",
                        "params": { "target": { "qualified_name": "config" }, "recursive": true }
                    }
                }),
            ),
            (
                "discover_cursor_stale_v1",
                json!({
                    "workspace": ws,
                    "cursor": "discover-v1.e30.0000000000000000",
                    "request": {
                        "mode": "list_contents",
                        "params": { "target": { "qualified_name": "config" }, "recursive": true }
                    }
                }),
            ),
            (
                "discover_option_not_applicable",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "structural_summary",
                        "params": { "role": "crate_metrics", "symbol_limit": 5 }
                    }
                }),
            ),
            (
                "discover_unknown_crate",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_signature",
                        "params": { "scope": { "crate_name": "no_such_crate" }, "returns_type_pattern": "String" }
                    }
                }),
            ),
            (
                "discover_empty_query",
                json!({
                    "workspace": ws,
                    "request": {
                        "mode": "by_content",
                        "params": { "query": "   ", "kind": "text" }
                    }
                }),
            ),
            (
                "discover_workspace_not_found",
                json!({
                    "workspace": "/nonexistent-track4-slice5-missing-ws",
                    "request": { "mode": "lookup", "params": { "name": "config" } }
                }),
            ),
        ];
        for (label, args) in discover_exec_cases {
            let map = args.as_object().expect("args object").clone();
            let params = rmc_tools_params_request::parse_discover_params_v2(map)
                .unwrap_or_else(|e| panic!("parse failed for `{label}`: {e:?}"));
            let err = rmc_tools_discover::discover::discover_observed_with_request(
                params,
                Some(&args),
                &router.runtime,
                router.runtime.workspace_locks(),
                Some(router.runtime.search_cache()),
            )
            .await
            .expect_err(&format!("expected error for `{label}`"));
            assert_v2_error(label, "discover", err);
        }

        // 3. Observe execution/navigation/validation/cursor errors
        let observe_exec_cases: Vec<(&str, Value)> = vec![
            (
                "observe_unresolved_name",
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "qualified_name": "no_such_crate::missing" } }
                }),
            ),
            (
                "observe_unresolved_exports_consumer",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "goto",
                        "params": { "qualified_name": "config", "exports_consumer": "no_such_consumer" }
                    }
                }),
            ),
            (
                "observe_view_too_large",
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "qualified_name": "config::paths::data_dir", "budget": 1 } }
                }),
            ),
            (
                "observe_step_depth_zero_indexed",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "steps": [
                                { "step": "show_body" },
                                { "step": "show_callers", "depth": 0 }
                            ]
                        }
                    }
                }),
            ),
            (
                "observe_trail_zoom_in_invalid_scale",
                json!({
                    "workspace": ws,
                    "request": {
                        "lens": "follow_trail",
                        "params": {
                            "qualified_name": "config::paths::data_dir",
                            "steps": [
                                { "step": "show_body" },
                                { "step": "zoom_in" }
                            ]
                        }
                    }
                }),
            ),
            (
                "observe_cursor_invalid",
                json!({
                    "workspace": ws,
                    "request": { "lens": "show_body", "params": { "cursor": "bad-cursor" } }
                }),
            ),
            (
                "observe_invalid_node_id",
                json!({
                    "workspace": ws,
                    "request": { "lens": "goto", "params": { "node_id": "zzzz" } }
                }),
            ),
        ];
        for (label, args) in observe_exec_cases {
            let map = args.as_object().expect("args object").clone();
            let params = rmc_tools_params_request::parse_observe_params_v2(map)
                .unwrap_or_else(|e| panic!("parse failed for `{label}`: {e:?}"));
            let err = router
                .observe_typed(params)
                .await
                .expect_err(&format!("expected error for `{label}`"));
            assert_v2_error(label, "observe", err);
        }

        // 4. Isolated v2 internal error
        let internal =
            rmc_tools_common::response::v2_internal_error("test_op")(anyhow::anyhow!("boom"));
        assert_v2_error("v2_internal_error", "discover", internal);
    }
}
