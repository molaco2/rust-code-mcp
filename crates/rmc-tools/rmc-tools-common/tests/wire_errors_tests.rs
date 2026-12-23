use super::*;
use rmc_tools_params_request::request_field_path;
use rmcp::ErrorData as McpError;
use serde_json::{Value, json};

fn data(error: &McpError) -> &Value {
    error.data.as_ref().expect("data")
}

#[test]
fn a_request_error_has_one_wording_and_shape() {
    let error = request_error("unknown_value", "request.params.self_kind")
        .value("mut")
        .accepted(["none", "ref"])
        .into_error();
    assert_eq!(
        error.message,
        "unknown value `mut` for `request.params.self_kind`; accepted: none, ref"
    );
    assert_eq!(
        data(&error),
        &json!({ "kind": "unknown_value", "field": "request.params.self_kind", "value": "mut", "accepted": ["none", "ref"] })
    );
    assert!(is_v2_error(&error));
    let conflict = conflicting_fields("request.params.node_id", &["request.params.file"], "");
    assert!(
        conflict.message.contains("mutually exclusive"),
        "{}",
        conflict.message
    );
    assert!(is_v2_error(&conflict));
}

#[test]
fn request_field_paths_have_one_form() {
    assert_eq!(request_field_path("discover", "limit"), "limit");
    assert_eq!(
        request_field_path("observe", "limit"),
        "request.params.limit"
    );
    assert_eq!(
        request_field_path("discover", "scope.crate_name"),
        "request.params.scope.crate_name"
    );
    assert_eq!(request_field_path("observe", "workspace"), "workspace");
    assert_eq!(
        request_field_path("observe", "request.params.steps[0].depth"),
        "request.params.steps[0].depth"
    );
    assert_eq!(request_field_path("observe", ""), "request");
}

#[test]
fn parse_v2_names_the_field_and_offers_runnable_fix() {
    let unknown = json!({ "workspace": "/w", "bogus_key": 1, "request": { "mode": "lookup", "params": { "name": "x" } } });
    let error = crate::params::parse_discover_params_v2(unknown.as_object().unwrap().clone())
        .expect_err("unknown key");
    assert_eq!(data(&error)["kind"], "unknown_field");
    assert_eq!(data(&error)["field"], "bogus_key");
    assert!(error.message.contains("top-level"), "{}", error.message);
    assert!(data(&error)["fix"]["arguments"].get("bogus_key").is_none());
    assert!(crate::params::fix_parses("discover", &data(&error)["fix"]));

    let variant = json!({ "workspace": "/w", "request": { "lens": "zoom", "params": { "qualified_name": "a", "direction": "up" } } });
    let error = crate::params::parse_observe_params_v2(variant.as_object().unwrap().clone())
        .expect_err("unknown variant");
    assert_eq!(data(&error)["kind"], "unknown_value");
    assert_eq!(data(&error)["field"], "request.params.direction");
    assert_eq!(data(&error)["accepted"], json!(["in", "out"]));

    let missing = json!({ "workspace": "/w", "request": { "lens": "follow_trail", "params": { "qualified_name": "a", "steps": [{ "step": "show_callers" }] } } });
    let error = crate::params::parse_observe_params_v2(missing.as_object().unwrap().clone())
        .expect_err("missing depth");
    assert_eq!(data(&error)["kind"], "missing_field");
    assert_eq!(data(&error)["field"], "request.params.steps[0].depth");
}

#[test]
fn a_normalized_request_is_offered_only_when_it_parses() {
    let args = json!({ "workspace": "/w", "request": { "mode": "lookup" } });
    let error = crate::params::parse_discover_params_v2(args.as_object().unwrap().clone())
        .expect_err("params missing");
    assert!(
        data(&error).get("normalized_request").is_none(),
        "{error:?}"
    );
    assert!(data(&error).get("fix").is_none(), "{error:?}");
}

#[test]
fn v2_internal_error_carries_structured_kind_and_field() {
    let err = crate::response::v2_internal_error("read_txn")(anyhow::anyhow!("boom"));
    assert_eq!(data(&err)["kind"], "internal_error");
    assert_eq!(data(&err)["field"], "request");
    assert!(is_v2_error(&err));
}
