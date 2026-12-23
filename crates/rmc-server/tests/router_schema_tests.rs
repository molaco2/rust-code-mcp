use super::*;
use crate::router::test_support::*;

/// The `tools/list` entry of `name`, compact, as the server sends it.
fn listed(name: &str) -> Value {
    let router = test_router();
    let tool = router
        .tool_router
        .list_all()
        .into_iter()
        .find(|tool| tool.name.as_ref() == name)
        .unwrap_or_else(|| panic!("{name} registered"));
    serde_json::to_value(&tool).expect("tool serializes")
}

/// Every property name of a schema (the keys of every `properties` object in it).
fn property_names(schema: &Value) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let mut stack = vec![schema];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(object) => {
                if let Some(Value::Object(properties)) = object.get("properties") {
                    names.extend(properties.keys().cloned());
                }
                stack.extend(object.values());
            }
            Value::Array(items) => stack.extend(items.iter()),
            _ => {}
        }
    }
    names
}

fn listed_bytes(name: &str) -> usize {
    serde_json::to_string(&listed(name)).expect("compact").len()
}

/// Exit criterion of proposal section 12 (on-point slice 6b): the two schemas together, compact,
/// as `tools/list` sends them (name, description and input schema), are at most 25 KB.
#[test]
fn exit_the_two_tool_schemas_together_are_at_most_25_kb() {
    let bytes = listed_bytes("discover") + listed_bytes("observe");
    assert!(bytes <= 25 * 1024, "the two schemas are {bytes} bytes");
}

#[test]
fn the_lean_schema_keeps_the_answer_options_and_leaves_the_knobs_to_tool_schema() {
    let observe = serde_json::to_string(&listed("observe")["inputSchema"]).expect("schema");
    for needle in [
        "goto",
        "zoom",
        "show_body",
        "show_callers",
        "follow_trail",
        "qualified_name",
        "node_id",
        "byte_start",
        "line_start",
        "detail",
        "include_call_trees",
        "include_coverage",
        "include_tests",
        "steps",
        "cursor",
        "exports_kind",
        "pub_use",
        "caller_target_kinds",
    ] {
        assert!(
            observe.contains(needle),
            "observe lists {needle}: {observe}"
        );
    }
    let listed_observe = property_names(&listed("observe")["inputSchema"]);
    let full_observe = property_names(
        &serde_json::to_value(&*full_input_schema("observe").expect("full")).expect("full"),
    );
    for knob in OBSERVE_TUNING {
        assert!(
            !listed_observe.contains(*knob),
            "the knob {knob} is in tool_schema only"
        );
        assert!(full_observe.contains(*knob), "{knob}");
    }
    let discover = serde_json::to_string(&listed("discover")["inputSchema"]).expect("schema");
    for needle in [
        "workspace_overview",
        "lookup",
        "by_content",
        "similar_to",
        "cluster",
        "by_signature",
        "by_attribute",
        "structural_summary",
        "list_contents",
        "embedding_profile",
        "include_symbols",
        "rules",
        "cursor",
        "limit",
        "offset",
        "summary",
    ] {
        assert!(discover.contains(needle), "discover lists {needle}");
    }
    let listed_discover = property_names(&listed("discover")["inputSchema"]);
    let full_discover = property_names(
        &serde_json::to_value(&*full_input_schema("discover").expect("full")).expect("full"),
    );
    for knob in DISCOVER_TUNING {
        assert!(!listed_discover.contains(*knob), "{knob}");
        assert!(full_discover.contains(*knob), "{knob}");
    }
    // No JSON-Schema noise, and no `additionalProperties` that would refuse a knob.
    for noise in [
        "\"$schema\"",
        "\"nullable\"",
        "\"additionalProperties\"",
        "\"title\"",
    ] {
        assert!(
            !observe.contains(noise) && !discover.contains(noise),
            "{noise}"
        );
    }
}

#[test]
fn the_observe_lens_blocks_share_one_base() {
    let schema = listed("observe")["inputSchema"].clone();
    let definitions = schema
        .get("definitions")
        .or_else(|| schema.get("$defs"))
        .expect("definitions");
    let base = &definitions["ObserveCommon"]["properties"];
    for shared in ["qualified_name", "file", "detail", "include_coverage"] {
        assert!(base.get(shared).is_some(), "{shared} is shared: {base}");
    }
    for lens in OBSERVE_LENSES {
        let block = &definitions[*lens];
        assert!(
            block["allOf"][0]["$ref"]
                .as_str()
                .is_some_and(|reference| reference.ends_with("/ObserveCommon")),
            "{lens}: {block}"
        );
        assert!(
            block["properties"].get("qualified_name").is_none(),
            "{lens}"
        );
    }
}

/// Issue 05: `tools/list` exposes `include_call_trees` alongside `depth` on both
/// `ShowCallersParams` (via `ObserveCommon`) and `TrailStepParam::ShowCallers`, documents
/// `include_call_trees` in `depth`'s compact description, and stays strictly inside 25,600 B.
#[test]
fn issue_05_observe_tools_list_exposes_include_call_trees_alongside_depth() {
    let discover_bytes = listed_bytes("discover");
    let observe_tool = listed("observe");
    let observe_bytes = serde_json::to_string(&observe_tool)
        .expect("observe compact")
        .len();
    let total_bytes = discover_bytes + observe_bytes;
    assert!(
        total_bytes <= 25_600,
        "tools/list discover ({discover_bytes} B) + observe ({observe_bytes} B) = {total_bytes} B > 25,600 B"
    );

    let schema = &observe_tool["inputSchema"];
    let definitions = schema
        .get("definitions")
        .or_else(|| schema.get("$defs"))
        .expect("observe definitions");
    let common_trees = &definitions["ObserveCommon"]["properties"]["include_call_trees"];
    assert_eq!(common_trees["type"], "boolean", "{common_trees:#}");

    let show_callers = &definitions["ShowCallersParams"];
    assert!(
        show_callers["allOf"][0]["$ref"]
            .as_str()
            .is_some_and(|reference| reference.ends_with("/ObserveCommon")),
        "ShowCallersParams must inherit ObserveCommon: {show_callers:#}"
    );
    let depth_desc = show_callers["properties"]["depth"]["description"]
        .as_str()
        .expect("ShowCallersParams.depth description");
    assert!(
        depth_desc.contains("include_call_trees") && depth_desc.contains(')'),
        "ShowCallersParams.depth description must mention include_call_trees cleanly: {depth_desc}"
    );

    let trail_show_callers = definitions["TrailStepParam"]["oneOf"]
        .as_array()
        .expect("TrailStepParam.oneOf")
        .iter()
        .find(|variant| variant["properties"]["step"]["const"] == "show_callers")
        .expect("TrailStepParam::ShowCallers variant");
    let step_desc = trail_show_callers["description"]
        .as_str()
        .expect("TrailStepParam::ShowCallers description");
    assert!(
        step_desc.contains("include_call_trees") && step_desc.contains(')'),
        "TrailStepParam::ShowCallers description must mention include_call_trees cleanly: {step_desc}"
    );
    assert!(
        trail_show_callers["properties"].get("depth").is_some(),
        "TrailStepParam::ShowCallers must expose depth: {trail_show_callers:#}"
    );
    let step_trees = &trail_show_callers["properties"]["include_call_trees"];
    assert_eq!(step_trees["type"], "boolean", "{step_trees:#}");
    assert!(
        step_trees["description"]
            .as_str()
            .is_some_and(|desc| desc.contains("include_call_trees") && desc.contains(')')),
        "TrailStepParam::ShowCallers.include_call_trees description truncated: {step_trees:#}"
    );
}

#[test]
fn issue_06_discover_tools_list_exposes_workspace_overview_embedding_profile() {
    let discover_tool = listed("discover");
    let discover_bytes = serde_json::to_string(&discover_tool)
        .expect("discover compact")
        .len();
    let observe_bytes = listed_bytes("observe");
    assert!(
        discover_bytes + observe_bytes <= 25_600,
        "tools/list discover ({discover_bytes} B) + observe ({observe_bytes} B) > 25,600 B"
    );
    let schema = &discover_tool["inputSchema"];
    let defs = schema
        .get("definitions")
        .or_else(|| schema.get("$defs"))
        .expect("discover definitions");
    let field = &defs["WorkspaceOverviewParams"]["properties"]["embedding_profile"];
    assert_eq!(field["type"], "string", "{field:#}");
    assert!(
        field["description"]
            .as_str()
            .is_some_and(|desc| desc.contains("readiness") && !desc.ends_with("...")),
        "compact description must stay concise without ellipsis truncation: {field:#}"
    );
}

#[test]
fn issue_09_workspace_tools_list_exposes_max_depth_for_files() {
    let workspace_tool = listed("workspace");
    let max_depth = &workspace_tool["inputSchema"]["properties"]["max_depth"];
    assert!(
        max_depth["description"]
            .as_str()
            .is_some_and(|desc| desc.starts_with("[actions: files]") && desc.contains("1-based")),
        "workspace max_depth schema missing files scope: {max_depth:#}"
    );
    let path_desc = workspace_tool["inputSchema"]["properties"]["path"]["description"]
        .as_str()
        .expect("workspace path description");
    let tool_desc = workspace_tool["description"]
        .as_str()
        .expect("workspace description");
    for (tool_needle, path_needle) in [
        ("`.git`,", ".git,"),
        ("`.jj`,", ".jj,"),
        ("`target`,", "target,"),
        ("`.skeleton`,", ".skeleton,"),
        ("`.rust-code-mcp`,", ".rust-code-mcp,"),
        ("`.rmc`,", ".rmc,"),
        ("`.rmc-cache`,", ".rmc-cache,"),
        ("`.rmc-index`,", ".rmc-index,"),
        ("`.hypergraph`,", ".hypergraph,"),
        ("`.cache/rust-code-mcp*`", ".cache/rust-code-mcp*)"),
        ("excluded_directories", "excluded_directories"),
        ("total_exact: true", "total_exact: true"),
    ] {
        assert!(
            tool_desc.contains(tool_needle) && path_desc.contains(path_needle),
            "workspace docs missing `{tool_needle}` / `{path_needle}`: \
             desc={tool_desc} path={path_desc}"
        );
    }
}

#[test]
fn issue_10_discover_tools_list_exposes_compact_enum_lists_and_dead_pub_scope_hint() {
    let discover_bytes = listed_bytes("discover");
    let observe_bytes = listed_bytes("observe");
    assert!(
        discover_bytes + observe_bytes <= 25_600,
        "tools/list discover ({discover_bytes} B) + observe ({observe_bytes} B) > 25,600 B"
    );

    let schema = listed("discover")["inputSchema"].clone();
    let defs = schema
        .get("$defs")
        .or_else(|| schema.get("definitions"))
        .expect("discover definitions");
    for (block, field, expected) in [
        (
            "ClusterParams",
            "purpose",
            json!(["duplicate_pairs", "families"]),
        ),
        ("ClusterParams", "output_mode", json!(["clusters", "pairs"])),
        (
            "BySignatureParams",
            "self_kind",
            json!(["none", "owned", "ref", "ref_mut"]),
        ),
    ] {
        let prop = &defs[block]["properties"][field];
        assert_eq!(prop["type"], "string", "{block}.{field}: {prop:#}");
        assert_eq!(prop["enum"], expected, "{block}.{field}: {prop:#}");
        assert!(prop.get("$ref").is_none(), "{block}.{field}: {prop:#}");
    }
    assert!(
        defs.get("CrateTargetKind").is_some(),
        "shared CrateTargetKind enum must stay deduplicated in $defs"
    );
    let scope_desc = defs["StructuralParams"]["properties"]["scope"]["description"]
        .as_str()
        .expect("StructuralParams.scope description");
    for needle in [
        "dead_pub",
        "crate_name",
        "structural_summary",
        "dead_pub_report",
    ] {
        assert!(
            scope_desc.contains(needle),
            "StructuralParams.scope compact description missing `{needle}`: {scope_desc}"
        );
    }
    assert!(
        !scope_desc.ends_with("..."),
        "StructuralParams.scope compact description truncated: {scope_desc}"
    );
}

#[tokio::test]
async fn gap_02_discover_tools_list_exposes_inline_function_body_patterns_within_budgets() {
    let expected = json!([
        "unwrap",
        "expect",
        "panic_macros",
        "unwrap_unchecked",
        "transmute",
        "await_in_guard_scope",
        "self_recursion",
        "unbounded_loop"
    ]);
    let combined = listed_bytes("discover") + listed_bytes("observe");
    assert!(
        combined <= 25_600,
        "tools/list combined {combined} B > 25,600 B"
    );

    let schema = listed("discover")["inputSchema"].clone();
    let defs = schema
        .get("$defs")
        .or_else(|| schema.get("definitions"))
        .expect("discover definitions");
    assert!(defs.get("FunctionBodyPattern").is_none(), "{defs:#}");

    let prop = &defs["StructuralParams"]["properties"]["patterns"];
    assert_eq!(prop["type"], "array", "{prop:#}");
    assert!(
        prop["description"]
            .as_str()
            .is_some_and(|desc| desc.contains("function_body_pattern") && !desc.ends_with("...")),
        "{prop:#}"
    );
    let items = &prop["items"];
    assert_eq!(items["type"], "string", "{items:#}");
    assert_eq!(items["enum"], expected, "{items:#}");
    assert!(items.get("$ref").is_none(), "{items:#}");

    let result = test_router()
        .tool_schema(rmcp::handler::server::wrapper::Parameters(
            crate::router::ToolSchemaParams {
                name: "discover".to_owned(),
            },
        ))
        .await
        .expect("discover tool_schema");
    let raw = first_text(&crate::router::sent_result("tool_schema", result));
    let body: Value = serde_json::from_str(&raw).expect("json");
    let compact = serde_json::to_string(&body).expect("compact").len();
    assert!(
        raw.len() <= 65_536 && compact <= 65_536,
        "tool_schema(discover) pretty={} B compact={compact} B > 65,536 B",
        raw.len()
    );
    let full_defs = &body["input_schema"]["$defs"];
    assert_eq!(full_defs["FunctionBodyPattern"]["type"], "string");
    assert_eq!(full_defs["FunctionBodyPattern"]["enum"], expected);
    assert_eq!(
        full_defs["StructuralParams"]["properties"]["patterns"]["items"]["$ref"],
        "#/$defs/FunctionBodyPattern"
    );
}

#[test]
fn first_sentence_cuts_at_the_end_of_a_sentence_or_a_word() {
    assert_eq!(
        first_sentence("Response preset. Omitted: the default."),
        "Response preset."
    );
    assert_eq!(
        first_sentence("Max rows (default 10): more text"),
        "Max rows (default 10)"
    );
    assert_eq!(
        first_sentence("A `a.b` path stays whole"),
        "A `a.b` path stays whole"
    );
    let long = "word ".repeat(40);
    let cut = first_sentence(&long);
    assert!(
        cut.ends_with("...") && cut.chars().count() <= LEAN_DESCRIPTION_CHARS,
        "{cut}"
    );
}

/// On-point slice 6b (defect `0a 15-1`, proposal 12 "the response fields are documented"): the
/// tool_schema of both tools gives the full schema, the guide, and the response fields.
#[tokio::test]
async fn tool_schema_gives_the_full_schema_the_guide_and_the_response_fields() {
    let router = test_router();
    for name in ["discover", "observe"] {
        let result = router
            .tool_schema(rmcp::handler::server::wrapper::Parameters(
                crate::router::ToolSchemaParams {
                    name: name.to_owned(),
                },
            ))
            .await
            .expect("tool_schema");
        let body: Value = serde_json::from_str(&first_text(&result)).expect("json");
        let full = serde_json::to_value(&*full_input_schema(name).expect("full")).expect("full");
        assert_eq!(body["input_schema"], full, "{name}: the full schema");
        assert!(
            body["guide"]
                .as_str()
                .is_some_and(|guide| guide.len() > 1000),
            "{name}"
        );
        let fields = body["response_fields"]
            .as_object()
            .expect("response fields");
        for field in [
            "status.answered",
            "page",
            "<list>_page",
            "token_cost",
            "error.data",
        ] {
            assert!(fields.contains_key(field), "{name}: {field}");
        }
        // On-point slice 6c (the lean envelope): the version is `v`, the echoes are gone, and the
        // page says its defaults.
        assert!(fields.contains_key("v"), "{name}");
        for gone in ["schema_version", "request_kind", "data.mode"] {
            assert!(!fields.contains_key(gone), "{name}: {gone}");
        }
        assert!(
            fields["page"]
                .as_str()
                .is_some_and(|text| text.contains("offset (left out when 0)")),
            "{name}"
        );
    }
    // The documentation gaps of report section 12 and the defects they carry.
    let observe_guide = guide("observe").unwrap_or_default();
    for needle in ["never trims", "`directory`", "implementor", "`ids`"] {
        assert!(observe_guide.contains(needle), "observe guide: {needle}");
    }
    let discover_guide = guide("discover").unwrap_or_default();
    for needle in [
        "embedding_profiles.toml",
        "cached_only",
        "`directory`",
        "syn",
    ] {
        assert!(discover_guide.contains(needle), "discover guide: {needle}");
    }
    let discover_fields = response_fields("discover").expect("fields").to_string();
    for needle in [
        "row_claim_gaps",
        "truncated_rows_count",
        "cfg(test) copies",
        "edges_checked",
        "module_file",
    ] {
        assert!(
            discover_fields.contains(needle),
            "discover fields: {needle}"
        );
    }
    let observe_fields = response_fields("observe").expect("fields").to_string();
    for needle in [
        "kind_rank",
        "crates_hidden_by_target_kind",
        "enclosing_function",
        "uses",
    ] {
        assert!(observe_fields.contains(needle), "observe fields: {needle}");
    }
    // On-point slice 6c (the lean envelope): a response names a zoom rule by its id; tool_schema
    // gives each id with its sentence.
    for needle in [
        "most_salient_child: the most salient child",
        "first_item_in_source_order",
    ] {
        assert!(observe_fields.contains(needle), "observe fields: {needle}");
    }
}

/// kNN fix 5.4: `tool_schema(name="discover")` documents `match.strength`, the per-profile
/// `similar_to` score bands (Voyage, BGE, and default/Qwen3), and the query-relative
/// `by_content(semantic)` strength rule while staying well within the 64 KB response budget.
#[tokio::test]
async fn knn_5_4_tool_schema_discover_documents_match_strength_and_bands() {
    let body = fetch_tool_schema("discover").await;
    let fields = body["response_fields"]
        .as_object()
        .expect("response fields");
    let match_doc = fields["data.candidates[].match"]
        .as_str()
        .expect("data.candidates[].match doc");
    assert!(
        match_doc.contains("strength"),
        "match doc should reference strength: {match_doc}"
    );
    let strength_doc = fields["data.candidates[].match.strength"]
        .as_str()
        .expect("data.candidates[].match.strength doc");
    for needle in [
        "strong | related | weak",
        "openrouter-voyage-code-4",
        "0.93",
        "0.88",
        "local-cpu-small",
        "0.80",
        "0.75",
        "0.85",
        "by_content(semantic)",
        "top1",
        "rank10",
        "0.05",
        "0.03",
    ] {
        assert!(
            strength_doc.contains(needle),
            "match.strength doc missing `{needle}`: {strength_doc}"
        );
    }
    let mode_metadata_doc = fields["data.summary.mode_metadata"]
        .as_str()
        .expect("data.summary.mode_metadata doc");
    for needle in [
        "strength_bands",
        "strong_min",
        "related_min",
        "query_relative_cosine",
        "clear_peak",
    ] {
        assert!(
            mode_metadata_doc.contains(needle),
            "mode_metadata doc missing `{needle}`: {mode_metadata_doc}"
        );
    }
}

/// kNN fix 5.6: `tool_schema(name="discover")` guide recommends which search mode to use
/// (`hybrid` to find code that does X, `semantic` to explore a topic, `similar_to` for copies
/// with its kind-family default, `item_kind: "any"`, and `max_results`), makes project jargon
/// guidance explicit, documents 50..=500 paging and `match.strength`, and stays synced with
/// fixes 5.1–5.5 and 6.1–6.3 within the 64 KB response budget.
#[tokio::test]
async fn knn_5_6_tool_schema_discover_guide_documents_search_modes_jargon_paging_and_defaults() {
    let body = fetch_tool_schema("discover").await;
    let guide_text = body["guide"].as_str().expect("discover guide");
    for needle in [
        "`by_content` `hybrid` to find the code that does X",
        "`by_content` `semantic` to explore a topic",
        "up to 500",
        "`similar_to` to find copies",
        "anchor's kind family",
        "default_applied",
        "item_kind: \"any\"",
        "`max_results`",
        "Project jargon works with `hybrid`",
        "not with `semantic` alone",
        "`match.strength`",
        "`query_vector`",
        "`details.resolved: false`",
    ] {
        assert!(
            guide_text.contains(needle),
            "discover guide missing `{needle}`: {guide_text}"
        );
    }
    let fields = body["response_fields"]
        .as_object()
        .expect("response fields");
    assert!(
        fields["data.summary.mode_metadata"]
            .as_str()
            .is_some_and(|text| text.contains("query_vector")),
        "mode_metadata doc missing query_vector"
    );
    assert!(
        fields["diagnostics[].kind"]
            .as_str()
            .is_some_and(|text| text.contains("default_applied")),
        "diagnostics[].kind doc missing default_applied"
    );
    assert!(
        fields["data.candidates[].details"]
            .as_str()
            .is_some_and(|text| text.contains("resolved: false")),
        "details doc missing resolved: false"
    );
    let input_schema = body["input_schema"].to_string();
    assert!(
        input_schema.contains("k=10") && !input_schema.contains("k=60"),
        "ByContentParams.kind should document RRF k=10, not k=60"
    );
    assert!(
        input_schema.contains("growing up to 500"),
        "SimilarToParams.max_results should document default 50..=500 read behavior"
    );
}

#[tokio::test]
async fn phase_4_tool_schema_guides_document_auto_refresh_and_stay_within_size_budgets() {
    let tools_list_bytes = listed_bytes("discover") + listed_bytes("observe");
    assert!(
        tools_list_bytes <= 25_600,
        "tools/list discover+observe ({tools_list_bytes} B) exceeds 25,600 B"
    );
    for name in ["discover", "observe"] {
        let body = fetch_tool_schema(name).await;
        let guide = body["guide"].as_str().expect("guide");
        assert!(
            guide.contains("module edits") && guide.contains("Cargo plan changes"),
            "{name} guide must document automatic module refresh vs Cargo plan changes: {guide}"
        );
        assert!(
            guide.contains("Cargo.toml") && guide.contains("build.rs"),
            "{name} guide must name key Cargo plan triggers: {guide}"
        );
        let fields = body["response_fields"]
            .as_object()
            .expect("response_fields");
        assert!(
            fields["page"]
                .as_str()
                .is_some_and(|text| text.contains("order_by")),
            "{name} response_fields.page must document order_by"
        );
        assert!(
            fields["<list>_page"]
                .as_str()
                .is_some_and(|text| text.contains("order_by")),
            "{name} response_fields.<list>_page must document order_by"
        );
        if name == "observe" {
            assert!(
                fields["data.neighbors[]"]
                    .as_str()
                    .is_some_and(|text| text.contains("trait_impl_member")
                        && text.contains("kind_then_declaration_or_name")),
                "observe response_fields must document trait_impl_member and kind_then_declaration_or_name"
            );
            assert!(
                guide.contains("kind_then_declaration_or_name"),
                "observe guide must document kind_then_declaration_or_name"
            );
        } else {
            assert!(
                fields["data.summary.structural_aggregate.rows"]
                    .as_str()
                    .is_some_and(|text| text.contains("symbols_page")
                        && text.contains("refs_desc_then_qualified_name")),
                "discover response_fields must document symbols_page and refs_desc_then_qualified_name"
            );
        }
    }
}

async fn fetch_tool_schema(name: &str) -> Value {
    let result = test_router()
        .tool_schema(rmcp::handler::server::wrapper::Parameters(
            crate::router::ToolSchemaParams {
                name: name.to_owned(),
            },
        ))
        .await
        .unwrap_or_else(|e| panic!("{name} tool_schema: {e}"));
    let wire = first_text(&result);
    assert!(
        wire.len() <= rmc_tools_lifecycle::runtime::TOOL_SCHEMA_RESPONSE_BYTE_BUDGET,
        "tool_schema({name}) wire={} B > 65,536 B",
        wire.len()
    );
    let sent = first_text(&crate::router::sent_result("tool_schema", result));
    let body: Value = serde_json::from_str(&sent).expect("json");
    let compact = serde_json::to_string(&body).expect("compact").len();
    assert!(
        compact <= 65_536,
        "tool_schema({name}) compact={compact} B > 65,536 B"
    );
    body
}

#[tokio::test]
async fn gap_03_observe_schema_gates_include_siblings_within_budgets() {
    let discover_bytes = listed_bytes("discover");
    let observe_bytes = listed_bytes("observe");
    assert!(
        discover_bytes + observe_bytes <= 25_600,
        "tools/list discover ({discover_bytes} B) + observe ({observe_bytes} B) > 25,600 B"
    );
    assert!(!property_names(&listed("observe")["inputSchema"]).contains("include_siblings"));

    let body = fetch_tool_schema("observe").await;
    for lens in OBSERVE_LENSES {
        let prop = &body["input_schema"]["$defs"][*lens]["properties"]["include_siblings"];
        assert_eq!(prop["type"], json!(["boolean", "null"]), "{lens}: {prop:#}");
    }
    let guide = body["guide"].as_str().expect("guide");
    assert!(guide.contains("include_siblings=true") && guide.contains("include_siblings=false"));
    assert!(
        body["response_fields"]["data.neighbors[]"]
            .as_str()
            .is_some_and(|text| text.contains("include_siblings=true"))
    );
}

#[tokio::test]
async fn issue_41_lean_defaults_and_compact_codemap_schemas_stay_within_budgets() {
    let discover_bytes = listed_bytes("discover");
    let observe_bytes = listed_bytes("observe");
    let combined_bytes = discover_bytes + observe_bytes;
    assert!(
        combined_bytes <= 25_600,
        "tools/list discover ({discover_bytes} B) + observe ({observe_bytes} B) = {combined_bytes} B > 25,600 B"
    );
    eprintln!(
        "issue_41 schema bytes: discover={discover_bytes} B, observe={observe_bytes} B, combined={combined_bytes} B (budget 25,600 B)"
    );

    let ws_schema = serde_json::to_string(&listed("workspace")).expect("workspace schema");
    assert!(
        ws_schema.contains("25"),
        "workspace tools/list schema must document search default limit 25"
    );
    let cm_schema = serde_json::to_string(&listed("build_codemap")).expect("codemap schema");
    assert!(
        cm_schema.contains("30"),
        "build_codemap tools/list schema must document default max_nodes 30"
    );

    let body = fetch_tool_schema("discover").await;
    let compact = serde_json::to_string(&body).expect("compact").len();
    eprintln!("issue_41 tool_schema(discover) compact={compact} B (budget 65,536 B)");
    let guide = body["guide"].as_str().expect("guide");
    assert!(guide.contains("12 for name_collisions") && guide.contains("10 for dead_pub_report"));
    assert!(guide.contains("15 for by_content hybrid, cluster, structural"));
}

#[tokio::test]
async fn v6_slice_1_schema_docs_and_tools_list_budget() {
    let (discover_bytes, observe_bytes) = (listed_bytes("discover"), listed_bytes("observe"));
    let combined = discover_bytes + observe_bytes;
    eprintln!(
        "v6 slice 1 tools/list bytes: discover={discover_bytes} B, observe={observe_bytes} B, combined={combined} B (budget 25,600 B)"
    );
    assert!(combined <= 25_600, "tools/list {combined} B > 25,600 B");

    let desc = listed("discover")["description"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        desc.contains("{answered: false, complete: true, exhaustive: true}")
            && desc.contains("structural"),
        "{desc}"
    );

    let obs = fetch_tool_schema("observe").await;
    let goto = &obs["input_schema"]["$defs"]["GotoParams"]["properties"];
    let ec = goto["exports_consumer"]["description"].as_str().unwrap();
    let ek = goto["exports_kind"]["description"].as_str().unwrap();
    assert!(
        ec.contains("pub_use") && !ec.contains("with declared"),
        "{ec}"
    );
    assert!(ek.contains("pub_use") && ek.contains("declared"), "{ek}");
    let tree = obs["response_fields"]["data.callgraph.callers_tree / callees_tree"]
        .as_str()
        .unwrap();
    assert!(
        tree.contains("qualified_name") && !tree.contains("fn_qualified_name"),
        "{tree}"
    );

    let disc = fetch_tool_schema("discover").await;
    let guide = disc["guide"].as_str().unwrap();
    assert!(
        guide.contains("{answered: false, complete: true, exhaustive: true}")
            && guide.contains("structural"),
        "{guide}"
    );
    let ans = disc["response_fields"]["status.answered"].as_str().unwrap();
    assert!(
        ans.contains("{answered: false, complete: true, exhaustive: true}")
            && ans.contains("structural"),
        "{ans}"
    );
    let rows = disc["response_fields"]["data.summary.structural_aggregate.rows"]
        .as_str()
        .unwrap();
    assert!(rows.contains("direct_cargo_dep"), "{rows}");
}

#[tokio::test]
async fn v6_slice_3_list_contents_outline_schema_and_budgets() {
    let (discover_bytes, observe_bytes) = (listed_bytes("discover"), listed_bytes("observe"));
    let combined = discover_bytes + observe_bytes;
    eprintln!(
        "v6 slice 3 tools/list bytes: discover={discover_bytes} B, observe={observe_bytes} B, combined={combined} B (budget 25,600 B)"
    );
    assert!(combined <= 25_600, "tools/list {combined} B > 25,600 B");

    let lean = listed("discover")["inputSchema"].clone();
    let defs = lean
        .get("$defs")
        .or_else(|| lean.get("definitions"))
        .expect("discover definitions");
    let lc_props = &defs["ListContentsParams"]["properties"];
    let fmt = &lc_props["format"];
    assert_eq!(fmt["type"], "string", "{fmt:#}");
    assert_eq!(fmt["enum"], json!(["rows", "outline"]), "{fmt:#}");
    assert!(fmt.get("$ref").is_none(), "inlined string enum: {fmt:#}");
    assert!(
        fmt["description"]
            .as_str()
            .is_some_and(|d| d.contains("outline") && !d.ends_with("...")),
        "format description truncated or missing outline: {fmt:#}"
    );
    assert!(
        lc_props.get("max_bytes").is_none(),
        "max_bytes belongs in DISCOVER_TUNING, not tools/list"
    );

    // Keeping `properties.format` in `lean_object` must never leak string `"format": "uint"` hints.
    fn has_string_format(value: &Value) -> bool {
        match value {
            Value::Object(map) => {
                map.get("format").is_some_and(Value::is_string)
                    || map.values().any(has_string_format)
            }
            Value::Array(items) => items.iter().any(has_string_format),
            _ => false,
        }
    }
    for tool in ["discover", "observe"] {
        assert!(
            !has_string_format(&listed(tool)["inputSchema"]),
            "leaked JSON-Schema string `format` hint in tools/list({tool})"
        );
    }

    let full = fetch_tool_schema("discover").await;
    let compact = serde_json::to_string(&full).expect("compact").len();
    eprintln!("v6 slice 3 tool_schema(discover) compact={compact} B (budget 65,536 B)");
    assert!(
        compact <= 65_536,
        "tool_schema(discover) {compact} B > 65,536 B"
    );
    assert!(
        full["input_schema"]["$defs"]["ListContentsParams"]["properties"]
            .get("max_bytes")
            .is_some()
    );
    assert!(
        full["response_fields"]["data.outline_block"]
            .as_str()
            .is_some_and(|d| d.contains("outline") && d.contains("parse_fallbacks"))
    );
}

#[tokio::test]
async fn v6_slice_4_workspace_view_schema_and_budgets() {
    let (discover_bytes, observe_bytes) = (listed_bytes("discover"), listed_bytes("observe"));
    let combined = discover_bytes + observe_bytes;
    assert!(combined <= 25_600, "tools/list {combined} B > 25,600 B");

    let ws = listed("workspace");
    let view_desc = ws["inputSchema"]["properties"]["view"]["description"]
        .as_str()
        .expect("view desc");
    assert!(
        view_desc.starts_with("[actions: files, read, status]") && view_desc.contains("compact")
    );
    let ws_desc = ws["description"].as_str().expect("workspace desc");
    assert!(ws_desc.contains("paths_block") && ws_desc.contains("all 18 fields"));

    let full_discover = fetch_tool_schema("discover").await;
    let discover_schema_bytes = serde_json::to_string(&full_discover).unwrap().len();
    assert!(
        full_discover["response_fields"]["content[]"]
            .as_str()
            .is_some_and(|d| d.contains("paths_block"))
    );

    let full_workspace = fetch_tool_schema("workspace").await;
    let workspace_schema_bytes = serde_json::to_string(&full_workspace).unwrap().len();
    let view_variants: Vec<&str> =
        full_workspace["input_schema"]["$defs"]["WorkspaceStatusView"]["oneOf"]
            .as_array()
            .expect("WorkspaceStatusView oneOf")
            .iter()
            .filter_map(|v| v["const"].as_str())
            .collect();
    assert_eq!(view_variants, ["compact", "full"]);
    eprintln!(
        "v6 slice 4 schema bytes: tools/list discover={discover_bytes} B + observe={observe_bytes} B = {combined} B (<= 25,600 B); tool_schema(discover)={discover_schema_bytes} B, tool_schema(workspace)={workspace_schema_bytes} B (<= 65,536 B)"
    );
}
