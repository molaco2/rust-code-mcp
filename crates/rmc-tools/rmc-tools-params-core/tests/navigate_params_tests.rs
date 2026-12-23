// rmc-boundary: legacy-cargo
use super::*;
use serde_json::json;

#[test]
fn observe_request_deserializes_read_view_variants() {
    let goto = serde_json::from_value::<ObserveParams>(json!({
        "workspace": "/tmp/ws",
        "request": {
            "lens": "goto",
            "params": {
                "qualified_name": "my_crate::f",
                "detail": "inspect"
            }
        }
    }))
    .expect("goto lens should deserialize");
    assert_eq!(goto.workspace(), "/tmp/ws");
    assert_eq!(goto.directory(), "/tmp/ws");
    assert!(matches!(goto.request, ObserveRequest::Goto(_)));

    // Legacy top-level `directory` alias deserializes identically into `workspace`.
    let alias = serde_json::from_value::<ObserveParams>(json!({
        "directory": "/tmp/ws",
        "request": {
            "lens": "goto",
            "params": {
                "qualified_name": "my_crate::f"
            }
        }
    }))
    .expect("legacy top-level directory alias should deserialize");
    assert_eq!(alias.workspace(), "/tmp/ws");

    assert!(
        serde_json::from_value::<ObserveParams>(json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "read_file_content",
                "params": { "file_path": "/tmp/ws/Cargo.toml" }
            }
        }))
        .is_err()
    );
}

#[test]
fn navigate_params_reject_unknown_target_kind() {
    let params: GotoParams = serde_json::from_value(json!({
        "qualified_name": "my_crate::f",
        "include_target_kinds": ["bin", "unsupported_kind"]
    }))
    .expect("goto params should parse before view validation");

    let error = params
        .view_options
        .to_view_options()
        .expect_err("unsupported target kinds should fail validation");

    assert!(error.contains("unsupported_kind"));
}

#[test]
fn observe_schema_exposes_lenses_and_render_options() {
    let schema_value = serde_json::to_value(schemars::schema_for!(ObserveParams))
        .expect("observe schema should convert to JSON");
    let schema = serde_json::to_string(&schema_value).expect("observe schema should serialize");

    for needle in [
        "goto",
        "zoom",
        "show_body",
        "show_callers",
        "follow_trail",
        "include_target_kinds",
        "known_map_pane_key",
        "neighbor_limit",
        "exports_limit",
        "callsite_limit",
        "body_line_limit",
        "cursor",
        "line_offset",
        "line_limit",
        "allow_stale_snapshot",
        "\"ids\"",
        "hidden",
        "\"debug\"",
        "overview",
        "inspect",
    ] {
        assert!(schema.contains(needle), "schema missing {needle}: {schema}");
    }
    assert!(!schema.contains("read_file_content"));
    assert!(
        schema_value["properties"].get("workspace").is_some(),
        "observe schema must advertise top-level workspace: {schema}"
    );
    assert_eq!(
        schema_value["additionalProperties"], false,
        "observe schema must keep additionalProperties=false: {schema}"
    );
    assert!(
        !schema.contains("\"directory\""),
        "observe schema must not advertise legacy directory property: {schema}"
    );

    fn find_detail_enum(value: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
        match value {
            serde_json::Value::Object(object) => {
                if let Some(values) = object.get("enum").and_then(serde_json::Value::as_array) {
                    if values.iter().any(|value| value == "overview") {
                        return Some(values);
                    }
                }
                object.values().find_map(find_detail_enum)
            }
            serde_json::Value::Array(values) => values.iter().find_map(find_detail_enum),
            _ => None,
        }
    }

    let advertised = find_detail_enum(&schema_value)
        .expect("observe schema must advertise the detail preset enum");
    let advertised = advertised
        .iter()
        .map(|value| value.as_str().expect("detail enum values are strings"))
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        advertised,
        std::collections::BTreeSet::from(["debug", "inspect", "overview"])
    );
    for legacy in ["minimal", "compact", "full"] {
        assert!(
            !advertised.contains(legacy),
            "legacy alias {legacy} leaked into schema"
        );
    }
}

#[test]
fn read_view_detail_primary_names_and_legacy_aliases_parse_identically() {
    for (primary, legacy, expected) in [
        ("overview", "minimal", ReadViewDetailParam::Minimal),
        ("inspect", "compact", ReadViewDetailParam::Compact),
        ("debug", "full", ReadViewDetailParam::Full),
    ] {
        let primary: ReadViewDetailParam = serde_json::from_value(json!(primary))
            .expect("primary observe preset must deserialize");
        let legacy: ReadViewDetailParam = serde_json::from_value(json!(legacy))
            .expect("legacy observe preset alias must deserialize");
        assert_eq!(primary, expected);
        assert_eq!(legacy, expected);
        assert_eq!(primary, legacy);
    }
}

#[test]
fn read_view_id_style_defaults_to_hidden_and_parses_wire_names() {
    assert_eq!(
        ReadViewIdStyleParam::default(),
        ReadViewIdStyleParam::Hidden
    );
    for (name, expected) in [
        ("\"hidden\"", ReadViewIdStyleParam::Hidden),
        ("\"short\"", ReadViewIdStyleParam::Short),
        ("\"full\"", ReadViewIdStyleParam::Full),
    ] {
        let parsed: ReadViewIdStyleParam =
            serde_json::from_str(name).expect("id style name must deserialize");
        assert_eq!(parsed, expected);
    }
    assert!(serde_json::from_str::<ReadViewIdStyleParam>("\"raw\"").is_err());

    let defaults = ReadViewOptionsParams::default();
    assert_eq!(defaults.ids, None);
    assert_eq!(defaults.debug, None);
}

#[test]
fn observe_slice2_params_deserialize_and_appear_in_schema() {
    let goto = serde_json::from_value::<ObserveParams>(json!({
        "workspace": "/tmp/ws",
        "request": {
            "lens": "goto",
            "params": {
                "qualified_name": "app",
                "exports_consumer": "app::consumer",
                "exports_kind": "reexports"
            }
        }
    }))
    .expect("goto with exports_consumer/exports_kind");
    let ObserveRequest::Goto(goto) = goto.request else {
        panic!("expected goto");
    };
    assert_eq!(goto.exports_consumer.as_deref(), Some("app::consumer"));
    assert_eq!(goto.exports_kind, Some(ExportsKindParam::Reexports));

    let callers = serde_json::from_value::<ObserveParams>(json!({
        "workspace": "/tmp/ws",
        "request": {
            "lens": "show_callers",
            "params": {
                "qualified_name": "core_lib::f",
                "caller_crate": "app_bin"
            }
        }
    }))
    .expect("show_callers with caller_crate");
    let ObserveRequest::ShowCallers(callers) = callers.request else {
        panic!("expected show_callers");
    };
    assert_eq!(callers.caller_crate.as_deref(), Some("app_bin"));

    let trail = serde_json::from_value::<ObserveParams>(json!({
        "workspace": "/tmp/ws",
        "request": {
            "lens": "follow_trail",
            "params": {
                "qualified_name": "app::Thing",
                "steps": [
                    { "step": "follow_trail", "kind": "references", "group_by_module": true },
                    { "step": "follow_trail", "kind": "importers" },
                    { "step": "follow_trail", "kind": "dependencies" }
                ]
            }
        }
    }))
    .expect("follow_trail with new trail kinds");
    let ObserveRequest::FollowTrail(trail) = trail.request else {
        panic!("expected follow_trail");
    };
    assert_eq!(trail.steps.len(), 3);

    let schema = serde_json::to_string(&schemars::schema_for!(ObserveParams))
        .expect("observe schema serializes");
    for needle in [
        "exports_consumer",
        "exports_kind",
        "caller_crate",
        "references",
        "importers",
        "dependencies",
        "group_by_module",
    ] {
        assert!(schema.contains(needle), "observe schema missing {needle}");
    }
}

/// On-point slice 5b: a `show_callers` step takes its own `include_call_trees`, and the schema
/// says where each step's result is (`result_at`) and that the trails apply the role filter.
#[test]
fn a_trail_step_takes_call_trees_and_the_schema_states_the_step_results() {
    let trail = serde_json::from_value::<ObserveParams>(json!({
        "workspace": "/tmp/ws",
        "request": {
            "lens": "follow_trail",
            "params": {
                "qualified_name": "app::f",
                "steps": [{ "step": "show_callers", "depth": 2, "include_call_trees": true }]
            }
        }
    }))
    .expect("a show_callers step with include_call_trees");
    let ObserveRequest::FollowTrail(trail) = trail.request else {
        panic!("expected follow_trail");
    };
    assert_eq!(
        trail.steps,
        [TrailStepParam::ShowCallers {
            depth: 2,
            include_call_trees: Some(true)
        }]
    );
    let schema = serde_json::to_string(&schemars::schema_for!(ObserveParams))
        .expect("observe schema serializes");
    for needle in [
        "Every step's result is kept",
        "result_at",
        "count_only",
        "the callers, references and importers trails",
        "always the focus's own crate",
    ] {
        assert!(schema.contains(needle), "observe schema missing {needle}");
    }
}

#[test]
fn observe_accepts_legacy_nested_directory_across_all_five_lenses_and_rejects_two_roots() {
    let legacy_payloads = [
        (
            "goto",
            json!({
                "request": {
                    "lens": "goto",
                    "params": { "directory": "/legacy/ws", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "zoom",
            json!({
                "request": {
                    "lens": "zoom",
                    "params": {
                        "directory": "/legacy/ws",
                        "direction": "in",
                        "qualified_name": "my_crate"
                    }
                }
            }),
        ),
        (
            "show_body",
            json!({
                "request": {
                    "lens": "show_body",
                    "params": { "directory": "/legacy/ws", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "show_callers",
            json!({
                "request": {
                    "lens": "show_callers",
                    "params": {
                        "directory": "/legacy/ws",
                        "qualified_name": "my_crate::f",
                        "depth": 1
                    }
                }
            }),
        ),
        (
            "follow_trail",
            json!({
                "request": {
                    "lens": "follow_trail",
                    "params": {
                        "directory": "/legacy/ws",
                        "qualified_name": "my_crate::f",
                        "steps": [{ "step": "follow_trail", "kind": "callers" }]
                    }
                }
            }),
        ),
    ];
    for (lens, payload) in legacy_payloads {
        let parsed = serde_json::from_value::<ObserveParams>(payload)
            .unwrap_or_else(|err| panic!("legacy nested directory failed for {lens}: {err}"));
        assert_eq!(parsed.workspace(), "/legacy/ws", "{lens}");
    }

    // Two roots are always rejected — even when their values agree.
    for (label, payload) in [
        (
            "workspace + conflicting nested directory",
            json!({
                "workspace": "/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "directory": "/ws-b", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "workspace + identical nested directory",
            json!({
                "workspace": "/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "directory": "/ws-a", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "top directory + identical nested directory",
            json!({
                "directory": "/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "directory": "/ws-a", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "top workspace + top directory",
            json!({
                "workspace": "/ws-a",
                "directory": "/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "nested workspace never accepted",
            json!({
                "request": {
                    "lens": "goto",
                    "params": { "workspace": "/ws-a", "qualified_name": "my_crate::f" }
                }
            }),
        ),
    ] {
        assert!(
            serde_json::from_value::<ObserveParams>(payload).is_err(),
            "{label} must be rejected"
        );
    }
}

#[test]
fn rejects_unknown_wrapper_fields_inside_observe_request() {
    for extra_key in ["limit", "summary", "extra"] {
        let err = serde_json::from_value::<ObserveParams>(json!({
            "workspace": "/abs/ws",
            "request": {
                "lens": "goto",
                "params": { "qualified_name": "my_crate::f" },
                extra_key: 1
            }
        }))
        .expect_err("unknown wrapper key inside observe request must be rejected");
        assert!(
            err.to_string().contains(r#"expected "lens" or "params""#),
            "{extra_key}: {err}"
        );
    }
}
