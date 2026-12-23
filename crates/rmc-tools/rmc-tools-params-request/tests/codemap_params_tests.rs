use serde_json::{from_value, json};

use super::*;

#[test]
fn codemap_format_parses_case_insensitively_and_rejects_unknown_values() {
    assert_eq!(CodemapFormat::parse(" JSON "), Ok(CodemapFormat::Json));
    assert_eq!(CodemapFormat::parse("Mermaid"), Ok(CodemapFormat::Mermaid));
    assert_eq!(CodemapFormat::parse("outline"), Ok(CodemapFormat::Outline));
    assert_eq!(CodemapFormat::parse("ALL"), Ok(CodemapFormat::All));
    let err = CodemapFormat::parse("concise").expect_err("unknown format");
    assert!(err.contains("unknown format `concise`"), "{err}");
    for expected in ["json", "mermaid", "outline", "all"] {
        assert!(err.contains(expected), "{err}");
    }
}

#[test]
fn build_codemap_params_schema_documents_format_and_embedding_profiles() {
    let schema_value = serde_json::to_value(schemars::schema_for!(BuildCodemapParams))
        .expect("BuildCodemapParams schema value");
    let schema = serde_json::to_string(&schema_value).expect("BuildCodemapParams schema");
    for needle in [
        "workspace",
        "task_prompt",
        "seed_qualified_names",
        "format",
        "include_tests",
        "local-cpu-small",
        "openrouter-qwen3-8b",
        "openrouter-text-embedding-3-large",
    ] {
        assert!(schema.contains(needle), "missing {needle} in {schema}");
    }
    let props = &schema_value["properties"];
    let desc = props["include_tests"]["description"].as_str();
    assert!(
        desc.is_some_and(|d| d.contains("default false")),
        "{schema}"
    );
    assert!(props.get("workspace").is_some(), "{schema}");
    assert!(!schema.contains("\"directory\""), "{schema}");
    let parsed: BuildCodemapParams =
        from_value(json!({ "workspace": "/abs/workspace", "task_prompt": "trace routing" }))
            .expect("workspace field deserializes");
    assert_eq!(parsed.workspace, "/abs/workspace");
    assert_eq!(parsed.include_tests, None);
    let alias: BuildCodemapParams = from_value(json!({
        "directory": "/abs/workspace",
        "task_prompt": "trace routing",
        "include_tests": true
    }))
    .expect("legacy directory alias deserializes");
    assert_eq!(alias.workspace, "/abs/workspace");
    assert_eq!(alias.include_tests, Some(true));
}
