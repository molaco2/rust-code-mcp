use super::*;

fn text_of(result: &CallToolResult, index: usize) -> &str {
    &result.content[index]
        .as_text()
        .expect("text content block")
        .text
}

#[test]
fn a_nested_null_member_is_removed_and_the_member_order_stays() {
    let text = r#"{"z":1,"data":{"rows":[{"name":"a","binding_kind":null,"module":null}],"module":null,"b":2},"a":null}"#;
    let rewritten = drop_null_members_in_text(text, &[]).expect("the text has null members");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&rewritten).expect("valid JSON"),
        serde_json::json!({"z": 1, "data": {"rows": [{"name": "a"}], "b": 2}}),
    );
    // The member order of the text stays: `z` before `data`, `rows` before `b`.
    let z = rewritten.find("\"z\"").expect("z");
    let data = rewritten.find("\"data\"").expect("data");
    let rows = rewritten.find("\"rows\"").expect("rows");
    let b = rewritten.find("\"b\"").expect("b");
    assert!(z < data && rows < b, "{rewritten}");
    assert!(!rewritten.contains("null"), "{rewritten}");
}

#[test]
fn an_array_null_and_empty_containers_stay() {
    let text = r#"{"sites":[null,{"evidence":null,"line":3},null],"empty_list":[],"empty_object":{},"gone":null}"#;
    let rewritten = drop_null_members_in_text(text, &[]).expect("the text has null members");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&rewritten).expect("valid JSON"),
        serde_json::json!({
            "sites": [null, {"line": 3}, null],
            "empty_list": [],
            "empty_object": {},
        }),
    );
}

#[test]
fn a_meaningful_null_stays_only_for_its_tool_and_path() {
    let text = r#"{"provider_usage":{"prompt_tokens":null,"cost":null,"cost_source":"unavailable"},"cost":null}"#;
    let result = CallToolResult::success(vec![rmcp::model::ContentBlock::text(text)]);
    let kept = drop_null_members("workspace", result);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text_of(&kept, 0)).expect("valid JSON"),
        serde_json::json!({"provider_usage": {"cost": null, "cost_source": "unavailable"}}),
    );

    let result = CallToolResult::success(vec![rmcp::model::ContentBlock::text(text)]);
    let other = drop_null_members("discover", result);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text_of(&other, 0)).expect("valid JSON"),
        serde_json::json!({"provider_usage": {"cost_source": "unavailable"}}),
    );
}

#[test]
fn a_text_with_no_null_member_or_no_json_is_not_rewritten() {
    assert_eq!(
        drop_null_members_in_text(r#"{"a":[null],"b":1}"#, &[]),
        None
    );
    assert_eq!(
        drop_null_members_in_text("indexed 12 files: null bytes 0", &[]),
        None
    );
    assert_eq!(drop_null_members_in_text("null", &[]), None);

    let result = CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(r#"{"status":"ok","focus":null}"#),
        rmcp::model::ContentBlock::text("plain caveat: value null"),
    ]);
    let result = drop_null_members("observe", result);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text_of(&result, 0)).expect("valid JSON"),
        serde_json::json!({"status": "ok"}),
    );
    assert_eq!(text_of(&result, 1), "plain caveat: value null");
}

#[test]
fn the_structured_content_loses_its_null_members_too() {
    let mut result = CallToolResult::success(Vec::new());
    result.structured_content = Some(serde_json::json!({"a": null, "b": {"c": null, "d": [null]}}));
    let result = drop_null_members("discover", result);
    assert_eq!(
        result.structured_content,
        Some(serde_json::json!({"b": {"d": [null]}})),
    );
}

#[test]
fn a_tool_schema_result_keeps_its_schema_nulls() {
    // The schema of a tool gives `"default": null` for its optional params; the `tool_schema`
    // result must be equal to the schema that tools/list gives.
    assert!(is_verbatim_tool("tool_schema"));
    assert!(!is_verbatim_tool("discover"));
    assert!(!is_verbatim_tool("workspace"));

    let text = r#"{"name":"discover","input_schema":{"properties":{"limit":{"default":null,"type":["integer","null"]}}}}"#;
    let result = CallToolResult::success(vec![rmcp::model::ContentBlock::text(text)]);
    assert_eq!(text_of(&drop_null_members("tool_schema", result), 0), text);
    let result = CallToolResult::success(vec![rmcp::model::ContentBlock::text(text)]);
    assert_ne!(text_of(&drop_null_members("discover", result), 0), text);

    let mut value: serde_json::Value = serde_json::from_str(text).expect("JSON");
    let before = value.clone();
    assert_eq!(
        drop_null_members_in_value_for_tool("tool_schema", &mut value),
        0
    );
    assert_eq!(value, before);

    let mut canonical = serde_json::json!({
        "status": "ok",
        "focus": null,
        "rows": [{"name": "x", "note": null}, null],
        "empty": {}
    });
    assert_eq!(
        drop_null_members_in_value_for_tool("observe", &mut canonical),
        2
    );
    assert_eq!(
        canonical,
        serde_json::json!({
            "status": "ok",
            "rows": [{"name": "x"}, null],
            "empty": {}
        })
    );
}

#[test]
fn drop_null_members_handles_nesting_past_depth_128() {
    let mut deep = serde_json::json!({"keep": 1, "drop": null});
    for _ in 0..150 {
        deep = serde_json::Value::Array(vec![deep]);
    }
    assert_eq!(
        drop_null_members_in_value_for_tool("discover", &mut deep),
        1
    );
    let mut cursor = &deep;
    for _ in 0..150 {
        cursor = &cursor[0];
    }
    assert_eq!(*cursor, serde_json::json!({"keep": 1}));
}
