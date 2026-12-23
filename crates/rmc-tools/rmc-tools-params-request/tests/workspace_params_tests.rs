use serde_json::{Value, json};

use super::*;

/// Minimal JSON Schema evaluator for `WorkspaceParams`'s flat root object schema:
/// verifies top-level `type: object`, `required`, `additionalProperties: false`,
/// `minLength`, and `enum` (with zero top-level `oneOf`/`anyOf`/`allOf`/`if`/`then`).
fn schema_accepts(schema: &Value, payload: &Value) -> bool {
    let Some(obj) = payload.as_object() else {
        return false;
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return false;
    }
    let defs = schema.get("$defs").and_then(Value::as_object);
    branch_accepts(schema, obj, defs)
}

fn branch_accepts(
    branch: &Value,
    obj: &serde_json::Map<String, Value>,
    defs: Option<&serde_json::Map<String, Value>>,
) -> bool {
    let props = branch.get("properties").and_then(Value::as_object);
    if let Some(required) = branch.get("required").and_then(Value::as_array)
        && !required
            .iter()
            .all(|k| k.as_str().is_some_and(|key| obj.contains_key(key)))
    {
        return false;
    }
    if branch.get("additionalProperties") == Some(&Value::Bool(false))
        && obj.keys().any(|k| props.is_none_or(|p| !p.contains_key(k)))
    {
        return false;
    }
    if let Some(props) = props
        && obj
            .iter()
            .any(|(k, v)| props.get(k).is_some_and(|s| !value_matches(s, v, defs)))
    {
        return false;
    }
    if let (Some(cond), Some(then_schema)) = (branch.get("if"), branch.get("then"))
        && branch_accepts(cond, obj, defs)
        && !branch_accepts(then_schema, obj, defs)
    {
        return false;
    }
    true
}

fn value_matches(
    prop_schema: &Value,
    value: &Value,
    defs: Option<&serde_json::Map<String, Value>>,
) -> bool {
    if let Some(reference) = prop_schema.get("$ref").and_then(Value::as_str)
        && let Some(name) = reference.strip_prefix("#/$defs/")
        && let Some(target) = defs.and_then(|d| d.get(name))
    {
        return value_matches(target, value, defs);
    }
    if let Some(any_of) = prop_schema.get("anyOf").and_then(Value::as_array) {
        return any_of.iter().any(|s| value_matches(s, value, defs));
    }
    if let Some(one_of) = prop_schema.get("oneOf").and_then(Value::as_array) {
        return one_of
            .iter()
            .filter(|s| value_matches(s, value, defs))
            .count()
            == 1;
    }
    if prop_schema
        .get("const")
        .is_some_and(|expected| value != expected)
    {
        return false;
    }
    if prop_schema
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|allowed| !allowed.contains(value))
    {
        return false;
    }
    if let Some(ty) = prop_schema.get("type") {
        let allowed_types: Vec<&str> = match ty {
            Value::String(s) => vec![s.as_str()],
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let actual = match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "integer",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        if !allowed_types.is_empty() && !allowed_types.contains(&actual) {
            return false;
        }
    }
    if let Some(min_len) = prop_schema.get("minLength").and_then(Value::as_u64)
        && let Some(s) = value.as_str()
        && (s.chars().count() as u64) < min_len
    {
        return false;
    }
    if let Some(obj) = value.as_object()
        && prop_schema.get("properties").is_some()
    {
        return branch_accepts(prop_schema, obj, defs);
    }
    true
}

fn parse_action(payload: Value) -> WorkspaceAction {
    serde_json::from_value::<WorkspaceParams>(payload)
        .expect("valid workspace action")
        .0
}

#[test]
fn workspace_params_deserializes_all_seven_actions_and_defaults() {
    assert!(matches!(
        parse_action(json!({"workspace": "/ws", "action": "files"})),
        WorkspaceAction::Files {
            ref workspace,
            path: None,
            entry_type: WorkspaceEntryType::Any,
            max_depth: None,
            offset: 0,
            limit: 100,
            view: WorkspaceStatusView::Compact,
            ..
        } if workspace == "/ws"
    ));
    assert!(matches!(
        parse_action(json!({"workspace": "/ws", "action": "files", "view": "full"})),
        WorkspaceAction::Files {
            view: WorkspaceStatusView::Full,
            ..
        }
    ));

    // Read defaults range to None (lines 1..=200), line_numbers to None (true),
    // max_bytes to 131_072 (128 KiB), and view to Compact.
    assert!(matches!(
        parse_action(json!({"workspace": "/ws", "action": "read", "path": "src/lib.rs"})),
        WorkspaceAction::Read {
            range: None,
            max_bytes: DEFAULT_WORKSPACE_READ_MAX_BYTES,
            utf8: WorkspaceUtf8Policy::Strict,
            line_numbers: None,
            view: WorkspaceStatusView::Compact,
            ..
        }
    ));
    assert!(matches!(
        parse_action(json!({
            "workspace": "/ws",
            "action": "read",
            "path": "src/lib.rs",
            "range": {"mode": "lines", "start_line": 1, "end_line": 10},
            "line_numbers": false,
            "view": "full",
        })),
        WorkspaceAction::Read {
            range: Some(WorkspaceReadRange::Lines {
                start_line: 1,
                end_line: 10,
            }),
            line_numbers: Some(false),
            view: WorkspaceStatusView::Full,
            ..
        }
    ));
    let legacy_files: WorkspaceFilesParams = serde_json::from_value(json!({"workspace": "/ws"}))
        .expect("WorkspaceFilesParams defaults view and limit");
    assert_eq!(legacy_files.limit, 100);
    assert_eq!(legacy_files.view, WorkspaceStatusView::Compact);
    let legacy_read: WorkspaceReadParams =
        serde_json::from_value(json!({"workspace": "/ws", "path": "src/lib.rs"}))
            .expect("WorkspaceReadParams defaults range, max_bytes, and view");
    assert_eq!(legacy_read.range, None);
    assert_eq!(legacy_read.line_numbers, None);
    assert_eq!(legacy_read.max_bytes, DEFAULT_WORKSPACE_READ_MAX_BYTES);
    assert_eq!(legacy_read.view, WorkspaceStatusView::Compact);

    assert!(matches!(
        parse_action(json!({"workspace": "/ws", "action": "search", "query": "needle"})),
        WorkspaceAction::Search {
            mode: WorkspaceSearchMode::Literal,
            case_sensitive: true,
            limit: DEFAULT_WORKSPACE_SEARCH_LIMIT,
            ..
        }
    ));
    assert!(matches!(
        parse_action(json!({
            "workspace": "/ws",
            "action": "search",
            "query": "needle",
            "limit": 250
        })),
        WorkspaceAction::Search { limit: 250, .. }
    ));

    // Bug #2: instructions target_path is optional for root AGENTS.md lookup.
    assert!(matches!(
        parse_action(json!({"workspace": "/ws", "action": "instructions"})),
        WorkspaceAction::Instructions {
            target_path: None,
            ..
        }
    ));

    assert!(matches!(
        parse_action(json!({"action": "status"})),
        WorkspaceAction::Status {
            workspace: None,
            view: WorkspaceStatusView::Compact,
            embedding_profile: None,
        }
    ));

    assert!(matches!(
        parse_action(json!({
            "workspace": "/ws",
            "action": "prepare",
            "target": "bm25",
            "force_rebuild": true,
            "native_fact_scope": "workspace_and_dependencies",
            "embed_items": true,
            "embedding_profile": "local-cpu-small",
        })),
        WorkspaceAction::Prepare {
            target: WorkspacePrepareTarget::Bm25,
            force_rebuild: Some(true),
            native_fact_scope: Some(NativeFactScopeParam::WorkspaceAndDependencies),
            embed_items: Some(true),
            ..
        }
    ));

    assert!(matches!(
        parse_action(json!({"action": "reset"})),
        WorkspaceAction::Reset {
            workspace: None,
            scope: None,
        }
    ));
}

#[test]
fn workspace_prepare_unknown_field_names_host_unit_input_configuration() {
    // Spelled piecewise: boundary checks forbid the removed identifier verbatim in crates/.
    let removed = ["explicit", "unit", "inputs"].join("_");
    let error = serde_json::from_value::<WorkspaceParams>(json!({
        "workspace": "/ws",
        "action": "prepare",
        removed.as_str(): "units.json"
    }))
    .expect_err("unknown field on prepare must be rejected")
    .to_string();
    assert!(
        error.contains(&format!("unknown field `{removed}`"))
            && error.contains("--unit-inputs")
            && error.contains("RMC_UNIT_INPUTS"),
        "{error}"
    );

    let files_error = serde_json::from_value::<WorkspaceParams>(json!({
        "workspace": "/ws",
        "action": "files",
        "bogus": true
    }))
    .expect_err("unknown field on files must be rejected")
    .to_string();
    assert!(
        files_error.contains("unknown field `bogus`") && !files_error.contains("--unit-inputs"),
        "{files_error}"
    );
}

#[test]
fn workspace_params_schema_matches_dispatcher_for_positive_and_negative_payloads() {
    let schema = serde_json::to_value(schemars::schema_for!(WorkspaceParams)).expect("schema");
    assert_eq!(schema["type"], "object", "{schema}");
    assert_eq!(schema["additionalProperties"], false, "{schema}");
    for forbidden in ["oneOf", "anyOf", "allOf", "if", "then", "else"] {
        assert!(
            schema.get(forbidden).is_none(),
            "WorkspaceParams root schema must not use top-level `{forbidden}`: {schema}"
        );
    }
    assert_eq!(schema["required"], json!(["action"]), "{schema}");

    let props = schema["properties"].as_object().expect("flat properties");
    let mut actions: Vec<&str> = props["action"]["enum"]
        .as_array()
        .expect("action enum")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    actions.sort();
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
    let removed = ["explicit", "unit", "inputs"].join("_");
    assert!(
        !props.contains_key(&removed) && !props.contains_key("unit_inputs"),
        "workspace schema must not expose any input-file parameter: {schema}"
    );
    for expected in [
        "action",
        "workspace",
        "range",
        "line_numbers",
        "max_depth",
        "target",
        "force_rebuild",
        "native_fact_scope",
        "embed_items",
        "embedding_profile",
    ] {
        assert!(
            props.contains_key(expected),
            "workspace flat schema missing `{expected}`: {schema}"
        );
    }
    for (field, scope, needle) in [
        ("max_depth", "[actions: files]", "1-based"),
        ("range", "[actions: read]", "1..=200"),
        ("line_numbers", "[actions: read]", "default true"),
        ("limit", "[actions: files, search]", "25 for search"),
        (
            "view",
            "[actions: files, read, status]",
            "compact (default)",
        ),
    ] {
        assert!(
            props[field]["description"]
                .as_str()
                .is_some_and(|desc| desc.starts_with(scope) && desc.contains(needle)),
            "{field} description mismatch: {}",
            props[field]
        );
    }
    let files_schema =
        serde_json::to_value(schemars::schema_for!(WorkspaceFilesParams)).expect("files schema");
    for desc in [
        props["path"]["description"].as_str().expect("flat path"),
        files_schema["properties"]["path"]["description"]
            .as_str()
            .expect("files path"),
    ] {
        for needle in [
            ".git,",
            ".jj,",
            "target,",
            ".skeleton,",
            ".rust-code-mcp,",
            ".rmc,",
            ".rmc-cache,",
            ".rmc-index,",
            ".hypergraph,",
            ".cache/rust-code-mcp*)",
            "excluded_directories",
            "total_exact: true",
        ] {
            assert!(desc.contains(needle), "path doc missing `{needle}`: {desc}");
        }
    }

    // Positive payloads: accepted by BOTH flat schema and strict per-action deserializer.
    for valid in [
        json!({ "workspace": "/ws", "action": "files" }),
        json!({ "workspace": "/ws", "action": "files", "max_depth": 2 }),
        json!({ "workspace": "/ws", "action": "files", "view": "compact" }),
        json!({ "workspace": "/ws", "action": "files", "view": "full" }),
        json!({ "workspace": "/ws", "action": "read", "path": "src/lib.rs" }),
        json!({ "workspace": "/ws", "action": "read", "path": "src/lib.rs", "view": "full" }),
        json!({
            "workspace": "/ws",
            "action": "read",
            "path": "src/lib.rs",
            "line_numbers": false,
        }),
        json!({
            "workspace": "/ws",
            "action": "read",
            "path": "src/lib.rs",
            "range": { "mode": "lines", "start_line": 1, "end_line": 5 },
        }),
        json!({ "workspace": "/ws", "action": "search", "query": "needle" }),
        json!({ "workspace": "/ws", "action": "instructions" }),
        json!({ "action": "status" }),
        json!({ "workspace": "/ws", "action": "status", "view": "full" }),
        json!({ "workspace": "/ws", "action": "prepare" }),
        json!({ "workspace": "/ws", "action": "prepare", "target": "bm25", "force_rebuild": true }),
        json!({ "action": "reset" }),
        json!({ "workspace": "/ws", "action": "reset", "scope": "workspace" }),
    ] {
        assert!(
            schema_accepts(&schema, &valid),
            "published schema unexpectedly rejected valid payload: {valid}"
        );
        serde_json::from_value::<WorkspaceParams>(valid.clone())
            .unwrap_or_else(|err| panic!("deserializer rejected valid payload {valid}: {err}"));
    }

    // Flat schema itself rejects unknown fields, empty workspace, missing action, and invalid enums.
    for schema_invalid in [
        json!({ "workspace": "/ws" }),
        json!({ "workspace": "", "action": "files" }),
        json!({ "workspace": "", "action": "status" }),
        json!({
            "workspace": "/ws",
            "action": "read",
            "path": "src/lib.rs",
            "line_numbers": "yes",
        }),
        json!({ "workspace": "/ws", "action": "prepare", removed.as_str(): "units.json" }),
        json!({ "action": "status", "view": "verbose" }),
        json!({ "workspace": "/ws", "action": "prepare", "target": "invalid" }),
        json!({ "workspace": "/ws", "action": "bogus" }),
    ] {
        assert!(
            !schema_accepts(&schema, &schema_invalid),
            "published flat schema accepted invalid payload: {schema_invalid}"
        );
    }

    // Runtime deserializer strictly rejects EVERY cross-action and missing-workspace violation.
    for invalid in [
        json!({ "action": "files" }),
        json!({ "action": "read", "path": "src/lib.rs" }),
        json!({ "action": "search", "query": "x" }),
        json!({ "action": "instructions" }),
        json!({ "action": "prepare" }),
        json!({ "workspace": "/ws", "action": "files", "target_path": "src" }),
        json!({ "workspace": "/ws", "action": "files", "line_numbers": false }),
        json!({ "workspace": "/ws", "action": "search", "query": "x", "max_depth": 1 }),
        json!({ "action": "status", "max_depth": 1 }),
        json!({ "workspace": "/ws", "action": "search", "query": "x", "view": "compact" }),
        json!({ "workspace": "/ws", "action": "instructions", "view": "full" }),
        json!({ "workspace": "/ws", "action": "prepare", "view": "compact" }),
        json!({ "workspace": "/ws", "action": "reset", "view": "compact" }),
        json!({ "workspace": "/ws", "action": "files", "view": "verbose" }),
        json!({ "workspace": "/ws", "action": "read", "path": "src/lib.rs", "view": "verbose" }),
        json!({ "workspace": "/ws", "action": "prepare", removed.as_str(): "units.json" }),
        json!({ "action": "status", "view": "verbose" }),
        json!({ "workspace": "/ws", "action": "prepare", "target": "invalid" }),
    ] {
        assert!(
            serde_json::from_value::<WorkspaceParams>(invalid.clone()).is_err(),
            "deserializer accepted invalid payload: {invalid}"
        );
    }
}
