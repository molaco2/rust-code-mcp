use super::*;

#[test]
fn compact_act_and_simulate_reject_removed_process_policy_fields() {
    let request = |field: &str| {
        format!(
            r#"{{"workspace":"/tmp/ws","op":{{"verb":"modify_body","target":{{"kind":"qualified","path":"demo::f"}},"replacement_body":"{{}}"}},"{field}":{{}}}}"#
        )
    };
    for removed in [
        "verification",
        "attestation",
        "compile_identity",
        "post_write_verification",
    ] {
        let act_error = serde_json::from_str::<ActEditParams>(&request(removed))
            .expect_err("removed act policy must fail closed");
        assert!(
            act_error
                .to_string()
                .contains(&format!("unknown field `{removed}`")),
            "{act_error}"
        );
        let sim_error = serde_json::from_str::<SimulateEditParams>(&request(removed))
            .expect_err("removed simulate policy must fail closed");
        assert!(
            sim_error
                .to_string()
                .contains(&format!("unknown field `{removed}`")),
            "{sim_error}"
        );
    }
}

#[test]
fn compact_act_and_simulate_schemas_are_flat_strict_objects_without_process_policy() {
    let act_value = serde_json::to_value(schemars::schema_for!(ActEditParams)).unwrap();
    let simulate_value = serde_json::to_value(schemars::schema_for!(SimulateEditParams)).unwrap();

    for (name, schema) in [("act", &act_value), ("simulate", &simulate_value)] {
        assert_eq!(schema["type"], "object", "{name}: {schema}");
        assert_eq!(
            schema["additionalProperties"], false,
            "{name} must set additionalProperties=false: {schema}"
        );
        for forbidden in ["oneOf", "anyOf", "allOf", "if", "then", "else"] {
            assert!(
                schema.get(forbidden).is_none(),
                "{name} must not publish top-level `{forbidden}`: {schema}"
            );
        }
        assert_eq!(
            schema["required"],
            serde_json::json!(["workspace"]),
            "{name}: {schema}"
        );
        let props = schema["properties"].as_object().unwrap();
        for removed in ["argv", "shell", "cargo_args", "features", "target"] {
            assert!(
                !props.contains_key(removed),
                "{name} retained top-level process field {removed}: {schema}"
            );
        }
    }

    let act = act_value.to_string();
    let simulate = simulate_value.to_string();
    for needle in [
        "witness",
        "graph_id",
        "digest",
        "delete_cascade",
        "allow_rebuild",
        "hunk_cursor",
        "hunk_limit",
        "mint_token",
        "max_nodes",
        "1..=256",
        "bounded_delete",
    ] {
        assert!(
            simulate.contains(needle),
            "simulate schema omitted {needle}: {simulate}"
        );
    }
    for needle in ["recover", "apply", "token", "workspace"] {
        assert!(act.contains(needle), "act schema omitted {needle}: {act}");
    }
    for removed in [
        "verification",
        "attestation",
        "compile_identity",
        "post_write_verification",
        "explicit_argv",
        "argv",
        "shell",
        "nix_develop",
        "nix_develop_cargo_check",
        "nix_develop_cargo_test",
        "timeout_secs",
        "max_tail_bytes",
    ] {
        assert!(
            !act.contains(removed),
            "act schema retained {removed}: {act}"
        );
        assert!(
            !simulate.contains(removed),
            "simulate schema retained {removed}: {simulate}"
        );
    }
}

#[test]
fn simulate_and_act_accept_valid_branches_and_reject_mixed_or_malformed_requests() {
    // Valid simulate branches
    let sim_edit: SimulateEditParams = serde_json::from_value(serde_json::json!({
        "workspace": "/ws",
        "op": {
            "verb": "modify_body",
            "target": {"kind": "qualified", "path": "demo::f"},
            "replacement_body": "{}"
        }
    }))
    .expect("default simulate edit");
    assert!(matches!(
        sim_edit.0,
        SimulateRequest::Edit(SimulateOpParams {
            allow_rebuild: true,
            hunk_cursor: 0,
            hunk_limit: 20,
            ..
        })
    ));

    let sim_check: SimulateEditParams = serde_json::from_value(serde_json::json!({
        "workspace": "/ws",
        "op": {
            "verb": "modify_body",
            "target": {"kind": "qualified", "path": "demo::f"},
            "replacement_body": "{}"
        },
        "allow_rebuild": false,
        "hunk_cursor": 2,
        "hunk_limit": 10
    }))
    .expect("read-only simulate check");
    assert!(matches!(
        sim_check.0,
        SimulateRequest::Edit(SimulateOpParams {
            allow_rebuild: false,
            hunk_cursor: 2,
            hunk_limit: 10,
            ..
        })
    ));

    let sim_cascade: SimulateEditParams = serde_json::from_value(serde_json::json!({
        "workspace": "/ws",
        "delete_cascade": {
            "target": {"kind": "qualified", "path": "demo::leaf"},
            "max_nodes": 32,
            "mint_token": true
        }
    }))
    .expect("simulate delete_cascade");
    assert!(matches!(
        sim_cascade.0,
        SimulateRequest::DeleteCascade(SimulateDeleteCascadeParams {
            delete_cascade: DeleteCascadeParams {
                max_nodes: Some(32),
                mint_token: Some(true),
                ..
            },
            ..
        })
    ));

    // Invalid simulate payloads (mixing op + delete_cascade, allow_rebuild on delete_cascade, missing both)
    for bad in [
        serde_json::json!({"workspace": "/ws"}),
        serde_json::json!({
            "workspace": "/ws",
            "op": {"verb": "inline", "target": {"kind": "qualified", "path": "a::b"}},
            "delete_cascade": {"target": {"kind": "qualified", "path": "a::b"}}
        }),
        serde_json::json!({
            "workspace": "/ws",
            "delete_cascade": {"target": {"kind": "qualified", "path": "a::b"}},
            "allow_rebuild": true
        }),
    ] {
        assert!(
            serde_json::from_value::<SimulateEditParams>(bad.clone()).is_err(),
            "simulate must reject invalid payload: {bad}"
        );
    }

    // Valid act branches
    let act_apply: ActEditParams = serde_json::from_value(serde_json::json!({
        "workspace": "/ws",
        "op": {"verb": "inline", "target": {"kind": "qualified", "path": "demo::f"}}
    }))
    .expect("implicit apply");
    assert!(matches!(act_apply.0, ActRequest::Apply(_)));

    let act_apply_explicit: ActEditParams = serde_json::from_value(serde_json::json!({
        "workspace": "/ws",
        "action": "apply",
        "op": {"verb": "inline", "target": {"kind": "qualified", "path": "demo::f"}}
    }))
    .expect("explicit apply");
    assert!(matches!(act_apply_explicit.0, ActRequest::Apply(_)));

    let act_recover: ActEditParams = serde_json::from_value(serde_json::json!({
        "workspace": "/ws",
        "action": "recover"
    }))
    .expect("act recover");
    assert!(matches!(act_recover.0, ActRequest::Recover(_)));

    // Invalid act payloads (recover with op/token/force, unknown action, missing op)
    for bad in [
        serde_json::json!({"workspace": "/ws"}),
        serde_json::json!({"workspace": "/ws", "action": "unknown"}),
        serde_json::json!({
            "workspace": "/ws",
            "action": "recover",
            "op": {"verb": "inline", "target": {"kind": "qualified", "path": "demo::f"}}
        }),
        serde_json::json!({"workspace": "/ws", "action": "recover", "token": {}}),
        serde_json::json!({"workspace": "/ws", "action": "recover", "force": true}),
    ] {
        assert!(
            serde_json::from_value::<ActEditParams>(bad.clone()).is_err(),
            "act must reject invalid payload: {bad}"
        );
    }
}

#[test]
fn delete_cascade_request_validates_target_forms_and_bounds() {
    let parse = |params: serde_json::Value| -> Result<DeleteCascadeParams, serde_json::Error> {
        serde_json::from_value::<SimulateEditParams>(serde_json::json!({
            "workspace": "/ws",
            "delete_cascade": params,
        }))
        .map(|parsed| match parsed.0 {
            SimulateRequest::DeleteCascade(cascade) => cascade.delete_cascade,
            other => panic!("expected delete_cascade, got {other:?}"),
        })
    };

    let hex = "ab".repeat(32);
    let node =
        parse(serde_json::json!({ "target": { "kind": "node", "hex": hex }, "max_nodes": 1 }))
            .unwrap();
    let (target, limits) = node.validated().unwrap();
    assert!(matches!(target, VerbTarget::Node(id) if id.to_hex() == hex));
    assert_eq!(limits, DeleteCascadeLimits { max_nodes: 1 });

    let qualified =
        parse(serde_json::json!({ "target": { "kind": "qualified", "path": "k::leaf" } })).unwrap();
    assert_eq!(
        qualified.validated().unwrap(),
        (
            VerbTarget::Qualified("k::leaf".into()),
            DeleteCascadeLimits {
                max_nodes: MAX_DELETE_CASCADE_NODES
            }
        )
    );

    for (params, needle) in [
        (
            serde_json::json!({ "target": { "kind": "qualified", "path": "k::leaf" }, "max_nodes": 0 }),
            "1..=256; got 0",
        ),
        (
            serde_json::json!({ "target": { "kind": "qualified", "path": "k::leaf" }, "max_nodes": MAX_DELETE_CASCADE_NODES + 1 }),
            "1..=256; got 257",
        ),
        (
            serde_json::json!({ "target": { "kind": "qualified", "path": "" } }),
            "must not be empty",
        ),
        (
            serde_json::json!({ "target": { "kind": "node", "hex": "zz".repeat(32) } }),
            "invalid hex",
        ),
        (
            serde_json::json!({ "target": { "kind": "node", "hex": "ab" } }),
            "64 chars",
        ),
    ] {
        let error = parse(params).unwrap().validated().expect_err(needle);
        assert!(error.contains(needle), "{needle}: {error}");
    }

    for params in [
        serde_json::json!({}),
        serde_json::json!({ "target": { "kind": "qualified", "path": "k::leaf" }, "scope": {} }),
        serde_json::json!({ "target": { "kind": "qualified", "path": "k::leaf" }, "dependents": [] }),
        serde_json::json!({ "target": { "kind": "file", "path": "src/lib.rs" } }),
        serde_json::json!({ "target": { "kind": "qualified", "path": "k::leaf" }, "max_nodes": -1 }),
    ] {
        assert!(parse(params.clone()).is_err(), "{params}");
    }
}

#[test]
fn canonical_tool_schema_examples_for_simulate_and_act_deserialize() {
    let sim_examples = rmc_tools_params_request::tool_schema_examples("simulate");
    assert_eq!(sim_examples.len(), 3, "{sim_examples:?}");
    for example in sim_examples {
        serde_json::from_value::<SimulateEditParams>(example.clone())
            .unwrap_or_else(|err| panic!("simulate example failed to parse: {err}: {example}"));
    }

    let act_examples = rmc_tools_params_request::tool_schema_examples("act");
    assert_eq!(act_examples.len(), 2, "{act_examples:?}");
    for example in act_examples {
        serde_json::from_value::<ActEditParams>(example.clone())
            .unwrap_or_else(|err| panic!("act example failed to parse: {err}: {example}"));
    }
}
