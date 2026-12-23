use rmcp::model::ErrorCode;
use serde_json::json;

use super::*;

fn discover_err(value: Value) -> McpError {
    parse_discover_params(
        value
            .as_object()
            .cloned()
            .expect("test payload is an object"),
    )
    .expect_err("payload should be refused")
}

fn observe_err(value: Value) -> McpError {
    parse_observe_params(
        value
            .as_object()
            .cloned()
            .expect("test payload is an object"),
    )
    .expect_err("payload should be refused")
}

#[test]
fn discover_empty_args_teach_the_wrapper_with_an_example() {
    let error = discover_err(json!({}));
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    let message = error.message.as_ref();
    assert!(message.contains("missing `request`"), "{message}");
    assert!(
        message.contains("got keys [(none)] at top level"),
        "{message}"
    );
    assert!(
            message.contains(r#"expected {"workspace": "/abs/workspace", "request": {"mode": "...", "params": {...}}}"#),
            "{message}"
        );
    assert!(
        message.contains("requires top-level `workspace`"),
        "{message}"
    );
    assert!(
            message.contains(r#"Example: {"workspace":"/abs/workspace","request":{"mode":"lookup","params":{"name":"my_crate::module::item"}}}"#),
            "{message}"
        );
    let data = error.data.as_ref().expect("structured guidance data");
    assert_eq!(data["kind"], "invalid_discover_params");
    // On-point slice 6b: the wrapper, the keys and the modes are in the message only.
    for duplicate in [
        "selector",
        "valid_selectors",
        "expected",
        "got_top_level_keys",
    ] {
        assert!(data.get(duplicate).is_none(), "{duplicate}: {data}");
    }
    assert!(data["example"]["request"]["mode"] == "lookup", "{data}");
}

#[test]
fn discover_missing_request_echoes_top_level_keys() {
    let error = discover_err(json!({ "workspace": "/tmp/ws" }));
    let message = error.message.as_ref();
    assert!(message.contains("missing `request`"), "{message}");
    assert!(
        message.contains("got keys [workspace] at top level"),
        "{message}"
    );
    assert!(
        !message.contains("requires top-level `workspace`"),
        "{message}"
    );
}

#[test]
fn discover_top_level_mode_fields_are_redirected_into_the_wrapper() {
    let error = discover_err(json!({
        "directory": "/tmp/ws",
        "mode": "lookup",
        "params": { "name": "my_crate::Thing" }
    }));
    let message = error.message.as_ref();
    assert!(message.contains("missing `request`"), "{message}");
    assert!(
            message.contains("found top-level `mode`, `params`: nest the discover selector and its params under `request`"),
            "{message}"
        );
    assert!(message.contains("Example:"), "{message}");
    let data = error.data.as_ref().expect("structured guidance data");
    assert_eq!(
        data["normalized_request"],
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "mode": "lookup",
                "params": { "name": "my_crate::Thing" }
            }
        })
    );
}

#[test]
fn discover_unknown_mode_lists_valid_modes() {
    let error = discover_err(json!({
        "directory": "/tmp/ws",
        "request": { "mode": "by_description", "params": {} }
    }));
    let message = error.message.as_ref();
    assert!(
        message.contains("unknown mode `by_description`"),
        "{message}"
    );
    assert!(
        message.contains(&format!("valid modes: [{}]", DISCOVER_MODES.join(", "))),
        "{message}"
    );
    let data = error.data.as_ref().expect("structured guidance data");
    assert!(data.get("normalized_request").is_none(), "{data}");
}

/// The guidance mode list is exactly the `DiscoverRequest` variants (P09 S15b added
/// `delete_cascade`): serde's unknown-variant message names every accepted mode.
#[test]
fn discover_mode_list_matches_the_request_variants() {
    let error = DiscoverParams::deserialize(&json!({
        "directory": "/tmp/ws",
        "request": { "mode": "no_such_mode", "params": {} }
    }))
    .expect_err("unknown mode");
    let message = error.to_string();
    let accepted = message
        .split("expected one of ")
        .nth(1)
        .expect("serde lists the accepted modes");
    let accepted = accepted.split('`').skip(1).step_by(2).collect::<Vec<_>>();
    assert_eq!(accepted, DISCOVER_MODES, "{message}");
}

#[test]
fn discover_missing_request_params_names_the_params_slot() {
    let error = discover_err(json!({
        "directory": "/tmp/ws",
        "request": { "mode": "lookup", "name": "my_crate::Thing" }
    }));
    let message = error.message.as_ref();
    assert!(
        message.contains(
            "missing `request.params`: arguments for mode `lookup` go in `request.params`"
        ),
        "{message}"
    );
    assert!(
        message.contains("move request-level `name` into `request.params`"),
        "{message}"
    );
}

#[test]
fn discover_lens_instead_of_mode_names_the_right_selector() {
    let error = discover_err(json!({
        "directory": "/tmp/ws",
        "request": { "lens": "lookup", "params": {} }
    }));
    let message = error.message.as_ref();
    assert!(
        message.contains("`lens` is the observe selector; discover uses `request.mode`"),
        "{message}"
    );
}

#[test]
fn discover_sibling_selector_at_any_level_suppresses_normalized_echo() {
    for payload in [
        json!({
            "directory": "/tmp/ws",
            "lens": "goto",
            "request": {
                "mode": "lookup",
                "params": { "name": "Thing", "provider": "semantic" }
            }
        }),
        json!({
            "directory": "/tmp/ws",
            "request": {
                "mode": "lookup",
                "lens": "goto",
                "params": { "name": "Thing", "provider": "semantic" }
            }
        }),
    ] {
        let error = discover_err(payload);
        let data = error.data.as_ref().expect("structured guidance data");
        assert!(data.get("normalized_request").is_none(), "{data}");
    }
}

#[test]
fn discover_duplicate_mode_must_agree_before_normalizing() {
    let conflicting = discover_err(json!({
        "directory": "/tmp/ws",
        "mode": "workspace_overview",
        "request": {
            "mode": "lookup",
            "params": { "name": "Thing", "provider": "semantic" }
        }
    }));
    let conflicting_data = conflicting.data.as_ref().expect("structured guidance data");
    assert!(
        conflicting_data.get("normalized_request").is_none(),
        "{conflicting_data}"
    );

    let identical = discover_err(json!({
        "directory": "/tmp/ws",
        "mode": "lookup",
        "request": {
            "mode": "lookup",
            "params": { "name": "Thing", "provider": "semantic" }
        }
    }));
    let identical_data = identical.data.as_ref().expect("structured guidance data");
    assert_eq!(
        identical_data["normalized_request"]["request"]["mode"],
        "lookup"
    );
}

#[test]
fn discover_params_level_failure_keeps_serde_detail_and_skips_the_example() {
    let error = discover_err(json!({
        "workspace": "/tmp/ws",
        "request": {
            "mode": "lookup",
            "params": { "name": "Thing", "provider": "semantic" }
        }
    }));
    let message = error.message.as_ref();
    assert!(message.contains("unknown field `provider`"), "{message}");
    assert!(
        message.contains("check `request.params` for mode `lookup`"),
        "{message}"
    );
    assert!(!message.contains("Example:"), "{message}");
    let data = error.data.as_ref().expect("structured guidance data");
    // On-point slice 1 (proposal 7.1.7): the request is already in the canonical wrapper, so the
    // normalized request would only repeat it; the parse error is in `message`, not in `data`.
    assert!(data.get("normalized_request").is_none(), "{data:#}");
    assert!(data.get("serde_error").is_none(), "{data:#}");
}

#[test]
fn discover_normalized_request_echo_bounds_caller_values() {
    let long_value = "x".repeat(400);
    let error = discover_err(json!({
        "workspace": "/tmp/ws",
        "request": {
            "mode": "lookup",
            "params": { "name": "Thing", "provider": long_value }
        }
    }));
    let data = error.data.as_ref().expect("structured guidance data");
    let echoed = data["normalized_request"]["request"]["params"]["provider"]
        .as_str()
        .expect("provider echo is a string");
    assert_eq!(echoed.chars().count(), 257);
    assert!(echoed.ends_with('…'), "{echoed}");
}

#[test]
fn observe_empty_args_teach_the_wrapper_with_an_example() {
    let error = observe_err(json!({}));
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    let message = error.message.as_ref();
    assert!(message.contains("missing `request`"), "{message}");
    assert!(
            message.contains(r#"expected {"workspace": "/abs/workspace", "request": {"lens": "...", "params": {...}}}"#),
            "{message}"
        );
    assert!(
        message.contains("requires top-level `workspace`"),
        "{message}"
    );
    assert!(
            message.contains(r#"Example: {"workspace":"/abs/workspace","request":{"lens":"goto","params":{"qualified_name":"my_crate::module::item","detail":"overview"}}}"#),
            "{message}"
        );
    let data = error.data.as_ref().expect("structured guidance data");
    assert_eq!(data["kind"], "invalid_observe_params");
    assert!(data.get("selector").is_none(), "{data}");
}

#[test]
fn observe_unknown_lens_lists_valid_lenses() {
    let error = observe_err(json!({
        "workspace": "/tmp/ws",
        "request": { "lens": "read_file_content", "params": { "file_path": "x" } }
    }));
    let message = error.message.as_ref();
    assert!(
        message.contains("unknown lens `read_file_content`"),
        "{message}"
    );
    assert!(
        message.contains("valid lenses: [goto, zoom, show_body, show_callers, follow_trail]"),
        "{message}"
    );
    let data = error.data.as_ref().expect("structured guidance data");
    assert!(data.get("normalized_request").is_none(), "{data}");
}

#[test]
fn observe_mode_instead_of_lens_names_the_right_selector() {
    let error = observe_err(json!({
        "workspace": "/tmp/ws",
        "request": { "mode": "goto", "params": {} }
    }));
    let message = error.message.as_ref();
    assert!(
            message.contains("`mode` is the discover selector; observe uses `request.lens` (one of [goto, zoom, show_body, show_callers, follow_trail])"),
            "{message}"
        );
}

#[test]
fn observe_wrapped_sibling_selector_suppresses_normalized_echo() {
    let error = observe_err(json!({
        "workspace": "/tmp/ws",
        "request": {
            "lens": "goto",
            "mode": "lookup",
            "params": {
                "qualified_name": "my_crate::f",
                "provider": "semantic"
            }
        }
    }));
    let data = error.data.as_ref().expect("structured guidance data");
    assert!(data.get("normalized_request").is_none(), "{data}");
}

#[test]
fn observe_legacy_nested_directory_parses_all_five_lenses_identically() {
    for payload in [
        json!({
            "request": {
                "lens": "goto",
                "params": { "directory": "/tmp/ws", "qualified_name": "my_crate::f" }
            }
        }),
        json!({
            "request": {
                "lens": "zoom",
                "params": {
                    "directory": "/tmp/ws",
                    "direction": "in",
                    "qualified_name": "my_crate"
                }
            }
        }),
        json!({
            "request": {
                "lens": "show_body",
                "params": { "directory": "/tmp/ws", "qualified_name": "my_crate::f" }
            }
        }),
        json!({
            "request": {
                "lens": "show_callers",
                "params": {
                    "directory": "/tmp/ws",
                    "qualified_name": "my_crate::f",
                    "depth": 1
                }
            }
        }),
        json!({
            "request": {
                "lens": "follow_trail",
                "params": {
                    "directory": "/tmp/ws",
                    "qualified_name": "my_crate::f",
                    "steps": [{ "step": "zoom_in" }]
                }
            }
        }),
    ] {
        assert_observe_roundtrip(payload);
    }
}

#[test]
fn observe_legacy_nested_directory_with_bad_lens_field_reports_bad_field_not_missing_workspace() {
    let error = observe_err(json!({
        "request": {
            "lens": "goto",
            "params": {
                "directory": "/tmp/ws",
                "qualified_name": "my_crate::f",
                "bogus_flag": true
            }
        }
    }));
    let message = error.message.as_ref();
    assert!(
        message.contains("unknown field `bogus_flag`"),
        "must identify bad lens field: {message}"
    );
    assert!(
        message.contains("check `request.params` for lens `goto`"),
        "{message}"
    );
    assert!(
        !message.contains("requires top-level `workspace`"),
        "valid legacy root must not be reported as missing workspace: {message}"
    );
    assert!(!message.contains("Example:"), "{message}");
}

#[test]
fn observe_rejects_two_roots_even_when_equal_without_normalized_retry() {
    for (label, payload) in [
        (
            "conflicting workspace and nested directory",
            json!({
                "workspace": "/tmp/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "directory": "/tmp/ws-b", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "equal workspace and nested directory",
            json!({
                "workspace": "/tmp/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "directory": "/tmp/ws-a", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "equal top directory and nested directory",
            json!({
                "directory": "/tmp/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "directory": "/tmp/ws-a", "qualified_name": "my_crate::f" }
                }
            }),
        ),
        (
            "equal top workspace and top directory",
            json!({
                "workspace": "/tmp/ws-a",
                "directory": "/tmp/ws-a",
                "request": {
                    "lens": "goto",
                    "params": { "qualified_name": "my_crate::f" }
                }
            }),
        ),
    ] {
        let error = observe_err(payload);
        let message = error.message.as_ref();
        assert!(
            message.contains("supply only one workspace root"),
            "{label}: {message}"
        );
        let data = error.data.as_ref().expect("structured guidance data");
        assert!(
            data.get("normalized_request").is_none(),
            "{label} must not emit normalized_request picking a root: {data}"
        );
    }
}

#[test]
fn observe_nested_workspace_is_redirected_to_top_level_workspace() {
    let error = observe_err(json!({
        "request": {
            "lens": "goto",
            "params": { "workspace": "/tmp/ws", "qualified_name": "my_crate::f" }
        }
    }));
    let message = error.message.as_ref();
    assert!(
        message.contains("observe also requires top-level `workspace`"),
        "{message}"
    );
    assert!(
        message.contains(
            "`workspace` belongs at the top level for observe, not inside `request.params`"
        ),
        "{message}"
    );
    let data = error.data.as_ref().expect("structured guidance data");
    assert_eq!(
        data["normalized_request"],
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "my_crate::f"
                }
            }
        })
    );
}

#[test]
fn observe_unexpected_top_level_key_reports_allowed_keys() {
    let error = observe_err(json!({
        "workspace": "/tmp/ws",
        "extra": true,
        "request": {
            "lens": "goto",
            "params": { "qualified_name": "my_crate::f" }
        }
    }));
    let message = error.message.as_ref();
    assert!(
        message.contains(
            "unexpected top-level keys [extra]; observe accepts only [workspace, request] at the top level"
        ),
        "{message}"
    );
}

#[test]
fn observe_error_data_wraps_unwrapped_lens_and_params() {
    let error = observe_err(json!({
        "lens": "goto",
        "directory": "/tmp/ws",
        "qualified_name": "my_crate::f"
    }));
    let data = error.data.as_ref().expect("structured guidance data");
    assert_eq!(
        data["normalized_request"],
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "my_crate::f"
                }
            }
        })
    );
}

#[test]
fn observe_missing_request_params_names_the_params_slot() {
    let error = observe_err(json!({
        "workspace": "/tmp/ws",
        "request": { "lens": "goto", "qualified_name": "x" }
    }));
    let message = error.message.as_ref();
    assert!(
        message
            .contains("missing `request.params`: arguments for lens `goto` go in `request.params`"),
        "{message}"
    );
    assert!(
        message.contains("move request-level `qualified_name` into `request.params`"),
        "{message}"
    );
}

// ---- Lenient-layer identity: valid shapes must deserialize exactly as the
// plain `Parameters<T>` extractor did. Payloads mirror the measurement
// harness call specs in `.plans/discover-observe-measure/capture_and_measure.py`.

fn assert_discover_roundtrip(payload: Value) {
    let via_guidance = parse_discover_params(payload.as_object().cloned().expect("object payload"))
        .expect("valid discover shape must parse through the guidance layer");
    let via_serde: DiscoverParams =
        serde_json::from_value(payload).expect("valid discover shape must parse via serde");
    assert_eq!(format!("{via_guidance:?}"), format!("{via_serde:?}"));
}

fn assert_observe_roundtrip(payload: Value) {
    let via_guidance = parse_observe_params(payload.as_object().cloned().expect("object payload"))
        .expect("valid observe shape must parse through the guidance layer");
    let via_serde: ObserveParams =
        serde_json::from_value(payload).expect("valid observe shape must parse via serde");
    assert_eq!(format!("{via_guidance:?}"), format!("{via_serde:?}"));
}

#[test]
fn valid_harness_discover_shapes_parse_identically() {
    for payload in [
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": { "mode": "workspace_overview", "params": {} }
        }),
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": {
                "mode": "workspace_overview",
                "params": { "include_metrics": true }
            }
        }),
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": {
                "mode": "lookup",
                "params": { "name": "rmc_tools::endpoints::discover::discover_with_freshness" }
            },
            "limit": 20
        }),
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": {
                "mode": "by_content",
                "params": {
                    "query": "RenderOptions response token_cost fingerprints",
                    "kind": "text"
                }
            },
            "limit": 20
        }),
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": {
                "mode": "by_content",
                "params": {
                    "query": "embedding profile semantic cache coverage why matched",
                    "kind": "hybrid",
                    "embedding_profile": "openrouter-text-embedding-3-large"
                }
            },
            "limit": 20
        }),
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": {
                "mode": "structural_summary",
                "params": { "role": "crate_edges" }
            },
            "limit": 50
        }),
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": {
                "mode": "list_contents",
                "params": {
                    "target": { "qualified_name": "rmc_tools::endpoints" },
                    "include_modules": true
                }
            },
            "limit": 50
        }),
        json!({
            "directory": "/tmp/ws",
            "allow_stale_snapshot": true,
            "request": {
                "mode": "by_signature",
                "params": { "scope": { "crate_name": "rmc_tools" } }
            },
            "limit": 50
        }),
    ] {
        assert_discover_roundtrip(payload);
    }
}

#[test]
fn valid_harness_observe_shapes_parse_identically() {
    for payload in [
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "rmc_tools::endpoints::discover::discover_with_freshness",
                    "allow_stale_snapshot": true
                }
            }
        }),
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "rmc_tools::endpoints::discover::discover_with_freshness",
                    "allow_stale_snapshot": true,
                    "detail": "compact"
                }
            }
        }),
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "zoom",
                "params": {
                    "qualified_name": "rmc_tools::endpoints",
                    "direction": "in",
                    "allow_stale_snapshot": true,
                    "detail": "compact"
                }
            }
        }),
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "show_body",
                "params": {
                    "qualified_name": "rmc_tools::endpoints::discover::discover_with_freshness",
                    "allow_stale_snapshot": true
                }
            }
        }),
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "show_callers",
                "params": {
                    "qualified_name": "rmc_tools::endpoints::discover::discover_with_freshness",
                    "allow_stale_snapshot": true,
                    "depth": 2
                }
            }
        }),
        json!({
            "workspace": "/tmp/ws",
            "request": {
                "lens": "follow_trail",
                "params": {
                    "qualified_name": "rmc_tools::endpoints",
                    "steps": [
                        { "step": "zoom_in" },
                        { "step": "show_callers", "depth": 1 }
                    ]
                }
            }
        }),
    ] {
        assert_observe_roundtrip(payload);
    }
}

/// On-point slice 1: the coverage detail and the neighbor list of the body and list lenses are
/// opt-in, and the examples show how to ask for them.
#[test]
fn the_canonical_examples_show_the_opt_in_detail() {
    assert!(
        tool_schema_examples("discover")
            .iter()
            .any(|example| example["include_coverage"] == true),
        "a discover example asks for the coverage detail"
    );
    assert!(
        tool_schema_examples("observe").iter().any(|example| {
            let params = &example["request"]["params"];
            params["neighbor_limit"].is_u64() && params["include_coverage"] == true
        }),
        "an observe example asks for neighbors and the coverage detail"
    );
}

/// On-point slice 1 part b: the examples show the closed `profile` set and a paged call list
/// with a kinds filter, which its cursor keeps.
#[test]
fn the_canonical_examples_show_the_closed_profile_and_a_filtered_call_page() {
    assert!(
        tool_schema_examples("discover")
            .iter()
            .any(|example| example["request"]["params"]["profile"] == "all"),
        "a discover example names a profile"
    );
    assert!(
        tool_schema_examples("observe").iter().any(|example| {
            let params = &example["request"]["params"];
            params["list"] == "callers" && params["caller_target_kinds"].is_array()
        }),
        "an observe example pages a filtered call list"
    );
}

/// On-point slice 1 (proposal 7.7.4): a missing `scope` says that it holds `crate_name`.
#[test]
fn a_missing_scope_names_crate_name() {
    let mut args = serde_json::Map::new();
    args.insert("workspace".into(), Value::from("/ws"));
    args.insert(
        "request".into(),
        serde_json::json!({ "mode": "by_signature", "params": {} }),
    );
    let error = parse_discover_params(args).expect_err("a missing scope is refused");
    assert!(
        error.message.contains("missing field `scope`"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("request.params.scope.crate_name"),
        "{}",
        error.message
    );
}

#[test]
fn all_default_tool_schema_examples_deserialize_and_use_workspace() {
    for (name, min_count) in [
        ("discover", 2usize),
        ("observe", 2usize),
        ("build_codemap", 2usize),
        ("tool_schema", 1usize),
        ("workspace", 7usize),
        ("simulate", 3usize),
        ("act", 2usize),
    ] {
        let examples = tool_schema_examples(name);
        assert!(
            examples.len() >= min_count,
            "{name} expected >= {min_count} examples, got {examples:?}"
        );
        for example in examples {
            if name != "tool_schema" {
                assert!(
                    example.get("workspace").and_then(Value::as_str).is_some(),
                    "{name} example must use top-level workspace: {example}"
                );
                assert!(
                    !example.to_string().contains("\"directory\""),
                    "{name} example must not use legacy directory key: {example}"
                );
            }
            match name {
                "discover" => {
                    serde_json::from_value::<DiscoverParams>(example.clone())
                        .unwrap_or_else(|err| panic!("discover example invalid: {err}: {example}"));
                }
                "observe" => {
                    serde_json::from_value::<ObserveParams>(example.clone())
                        .unwrap_or_else(|err| panic!("observe example invalid: {err}: {example}"));
                }
                "build_codemap" => {
                    serde_json::from_value::<crate::params::BuildCodemapParams>(example.clone())
                        .unwrap_or_else(|err| {
                            panic!("build_codemap example invalid: {err}: {example}")
                        });
                }
                "workspace" => {
                    serde_json::from_value::<crate::params::WorkspaceParams>(example.clone())
                        .unwrap_or_else(|err| {
                            panic!("workspace example invalid: {err}: {example}")
                        });
                }
                "tool_schema" => {
                    assert!(
                        example.get("name").and_then(Value::as_str).is_some(),
                        "tool_schema example must specify name: {example}"
                    );
                }
                _ => {}
            }
        }
    }
}

/// On-point slice 2: the examples show `allow_stale_snapshot` (answer at once from the last
/// snapshot while the rebuild runs) and the prepare step of a semantic `requires_setup`
/// (`embed_items` with the profile).
#[test]
fn the_canonical_examples_show_the_stale_read_and_the_semantic_setup_step() {
    assert!(
        tool_schema_examples("discover")
            .iter()
            .any(|example| example["allow_stale_snapshot"] == true),
        "a discover example answers stale at once"
    );
    assert!(
        tool_schema_examples("observe")
            .iter()
            .any(|example| example["request"]["params"]["allow_stale_snapshot"] == true),
        "an observe example answers stale at once"
    );
    assert!(
        tool_schema_examples("workspace").iter().any(|example| {
            example["action"] == "prepare"
                && example["embed_items"] == true
                && example["embedding_profile"] == "openrouter-voyage-code-4"
        }),
        "a workspace example is the semantic setup step"
    );
}

/// Changed on purpose in on-point slice 2: eight examples, `prepare` twice (plain, and the
/// semantic setup step with `embed_items` and the profile).
#[test]
fn workspace_tool_schema_examples_cover_all_seven_actions_and_deserialize() {
    let examples = tool_schema_examples("workspace");
    assert_eq!(examples.len(), 8, "{examples:?}");
    let mut actions = Vec::new();
    for example in examples {
        let action = example["action"]
            .as_str()
            .expect("workspace example has string action")
            .to_string();
        actions.push(action);
        let parsed: crate::params::WorkspaceParams = serde_json::from_value(example.clone())
            .unwrap_or_else(|err| {
                panic!("workspace example failed to deserialize: {err}: {example}")
            });
        let has_workspace = match &parsed.0 {
            crate::params::WorkspaceAction::Files { workspace, .. }
            | crate::params::WorkspaceAction::Read { workspace, .. }
            | crate::params::WorkspaceAction::Search { workspace, .. }
            | crate::params::WorkspaceAction::Instructions { workspace, .. }
            | crate::params::WorkspaceAction::Prepare { workspace, .. } => !workspace.is_empty(),
            crate::params::WorkspaceAction::Status { workspace, .. }
            | crate::params::WorkspaceAction::Reset { workspace, .. } => {
                workspace.as_deref().is_some_and(|w| !w.is_empty())
            }
        };
        assert!(has_workspace, "example missing workspace: {example}");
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
    for retired in [
        "workspace_files",
        "workspace_read",
        "workspace_search",
        "workspace_instructions",
        "health_check",
        "runtime_status",
        "enforcement_report",
        "build_hypergraph",
        "index_codebase",
        "clear_runtime",
        "check",
        "recover_workspace",
        "simulate_edit",
        "check_edit",
        "act_edit",
    ] {
        assert!(
            tool_schema_examples(retired).is_empty(),
            "retired tool {retired} should not have schema examples"
        );
    }
}

fn discover_v2_err(value: Value) -> McpError {
    parse_discover_params_v2(
        value
            .as_object()
            .cloned()
            .expect("test payload is an object"),
    )
    .expect_err("payload should be refused")
}

fn observe_v2_err(value: Value) -> McpError {
    parse_observe_params_v2(
        value
            .as_object()
            .cloned()
            .expect("test payload is an object"),
    )
    .expect_err("payload should be refused")
}

#[test]
fn v2_parse_error_by_content_duplicate_string_reports_exact_kind_field() {
    let error = discover_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "mode": "by_content",
            "params": {
                "kind": "my_query",
                "query": "my_query"
            }
        }
    }));
    let data = error.data.as_ref().expect("v2 error data");
    assert_eq!(data["kind"], "unknown_value", "{data:#}");
    assert_eq!(data["field"], "request.params.kind", "{data:#}");
    assert_eq!(data["value"], "my_query", "{data:#}");
}

#[test]
fn v2_parse_error_follow_trail_bad_step_enum_reports_exact_step_index() {
    let error = observe_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "lens": "follow_trail",
            "params": {
                "qualified_name": "my_val",
                "steps": [
                    { "step": "goto", "qualified_name": "my_val" },
                    { "step": "my_val" }
                ]
            }
        }
    }));
    let data = error.data.as_ref().expect("v2 error data");
    assert_eq!(data["kind"], "unknown_value", "{data:#}");
    assert_eq!(data["field"], "request.params.steps[1].step", "{data:#}");
    assert_eq!(data["value"], "my_val", "{data:#}");
}

#[test]
fn v2_parse_error_reports_exact_paths_for_unknown_missing_invalid_type_and_target_kind() {
    // unknown_field nested inside scope and inside follow_trail goto step
    let unknown_nested = discover_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "mode": "lookup",
            "params": {
                "name": "a::b",
                "scope": { "crate_name": "a", "extra_scope_key": 1 }
            }
        }
    }));
    let data = unknown_nested.data.as_ref().expect("data");
    assert_eq!(data["kind"], "unknown_field", "{data:#}");
    assert_eq!(
        data["field"], "request.params.scope.extra_scope_key",
        "{data:#}"
    );

    let unknown_observe_key = observe_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "lens": "follow_trail",
            "params": {
                "qualified_name": "a::b",
                "bogus_param_key": true,
                "steps": [
                    { "step": "zoom_in" }
                ]
            }
        }
    }));
    let data = unknown_observe_key.data.as_ref().expect("data");
    assert_eq!(data["kind"], "unknown_field", "{data:#}");
    assert_eq!(data["field"], "request.params.bogus_param_key", "{data:#}");

    // invalid_type with duplicate string value AND non-string boolean value
    let invalid_type_dup = discover_v2_err(json!({
        "workspace": "/abs/ws",
        "limit": "dup_str",
        "request": {
            "mode": "lookup",
            "params": { "name": "dup_str" }
        }
    }));
    let data = invalid_type_dup.data.as_ref().expect("data");
    assert_eq!(data["kind"], "invalid_type", "{data:#}");
    assert_eq!(data["field"], "limit", "{data:#}");

    let invalid_type_bool = observe_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "lens": "show_callers",
            "params": { "qualified_name": "a::b", "depth": true }
        }
    }));
    let data = invalid_type_bool.data.as_ref().expect("data");
    assert_eq!(data["kind"], "invalid_type", "{data:#}");
    assert_eq!(data["field"], "request.params.depth", "{data:#}");

    // missing_field nested in array element (discover rules[0].producer and observe steps[1].depth)
    let missing_rule_field = discover_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "mode": "structural_summary",
            "params": {
                "role": "forbidden_dependencies",
                "rules": [{ "consumer": "a" }]
            }
        }
    }));
    let data = missing_rule_field.data.as_ref().expect("data");
    assert_eq!(data["kind"], "missing_field", "{data:#}");
    assert_eq!(
        data["field"], "request.params.rules[0].producer",
        "{data:#}"
    );

    let missing_step_depth = observe_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "lens": "follow_trail",
            "params": {
                "qualified_name": "a::b",
                "steps": [
                    { "step": "zoom_in" },
                    { "step": "show_callers" }
                ]
            }
        }
    }));
    let data = missing_step_depth.data.as_ref().expect("data");
    assert_eq!(data["kind"], "missing_field", "{data:#}");
    assert_eq!(data["field"], "request.params.steps[1].depth", "{data:#}");

    // unknown target kind with duplicate string value in another field
    let bad_discover_target_kind = discover_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "mode": "by_content",
            "params": {
                "query": "my_kind",
                "kind": "text",
                "filters": { "target_kinds": ["lib", "my_kind"] }
            }
        }
    }));
    let data = bad_discover_target_kind.data.as_ref().expect("data");
    assert_eq!(data["kind"], "unknown_value", "{data:#}");
    assert_eq!(
        data["field"], "request.params.filters.target_kinds[1]",
        "{data:#}"
    );
    assert_eq!(data["value"], "my_kind", "{data:#}");

    let bad_observe_target_kind = observe_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "lens": "show_callers",
            "params": {
                "qualified_name": "a::b",
                "caller_crate": "my_kind",
                "caller_target_kinds": ["my_kind"]
            }
        }
    }));
    let data = bad_observe_target_kind.data.as_ref().expect("data");
    assert_eq!(data["kind"], "unknown_value", "{data:#}");
    assert_eq!(
        data["field"], "request.params.caller_target_kinds[0]",
        "{data:#}"
    );
    assert_eq!(data["value"], "my_kind", "{data:#}");
}

#[test]
fn lifts_misplaced_top_level_fields_for_discover_and_observe() {
    let discover = discover_v2_err(json!({
        "workspace": "/abs/ws",
        "request": {
            "mode": "by_content",
            "params": { "query": "session", "kind": "text" },
            "limit": 15,
            "summary": true
        }
    }));
    assert!(discover.message.contains("to top level"));
    let data = discover.data.as_ref().expect("discover v2 data");
    let args = &data["fix"]["arguments"];
    assert_eq!(data["kind"], "unknown_field");
    assert_eq!(data["field"], "request.limit");
    assert_eq!(args["limit"], 15);
    assert_eq!(args["summary"], true);
    assert!(args["request"].get("limit").is_none());
    assert!(fix_parses("discover", &data["fix"]));

    let observe_ws = observe_v2_err(json!({
        "request": {
            "lens": "goto",
            "workspace": "/abs/ws",
            "params": { "qualified_name": "my_crate::f" }
        }
    }));
    assert!(observe_ws.message.contains("to top level"));
    let obs = observe_ws.data.as_ref().expect("observe v2 data");
    let obs_args = &obs["fix"]["arguments"];
    assert_eq!(obs_args["workspace"], "/abs/ws");
    assert!(obs_args["request"].get("workspace").is_none() && fix_parses("observe", &obs["fix"]));
}
