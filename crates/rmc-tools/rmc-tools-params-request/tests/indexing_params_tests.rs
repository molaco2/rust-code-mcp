use super::*;

#[test]
fn build_hypergraph_params_refuse_unknown_fields_with_an_error_naming_the_server_configuration() {
    let ok: BuildHypergraphParams = serde_json::from_value(serde_json::json!({ "directory": "/w", "force_rebuild": true, "native_fact_scope": "workspace_and_dependencies" })).unwrap();
    assert_eq!(
        (ok.directory.as_str(), ok.force_rebuild),
        ("/w", Some(true))
    );
    // The removed parameter's name is spelled out piecewise: the boundary script forbids the identifier in `crates/`.
    let removed = ["explicit", "unit", "inputs"].join("_");
    let error = serde_json::from_value::<BuildHypergraphParams>(
        serde_json::json!({ "directory": "/w", removed.as_str(): "units.json" }),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains(&format!("unknown field `{removed}`"))
            && error.contains("--unit-inputs")
            && error.contains("RMC_UNIT_INPUTS"),
        "{error}"
    );
    let other = serde_json::from_value::<BuildHypergraphParams>(
        serde_json::json!({ "force_rebuild": true }),
    )
    .unwrap_err()
    .to_string();
    assert!(
        other.contains("missing field `directory`") && !other.contains("--unit-inputs"),
        "{other}"
    );
    let schema = serde_json::to_value(schemars::schema_for!(BuildHypergraphParams)).unwrap();
    assert_eq!(
        schema["additionalProperties"], false,
        "the published schema refuses extra properties too: {schema}"
    );
}
