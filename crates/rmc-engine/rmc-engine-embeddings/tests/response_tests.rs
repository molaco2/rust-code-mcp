use super::*;

#[test]
fn parses_embeddings_response_in_index_order() {
    let body = r#"{
            "data": [
                {"embedding": [3.0, 4.0], "index": 1},
                {"embedding": [1.0, 2.0], "index": 0}
            ],
            "model": "qwen/qwen3-embedding-8b",
            "object": "list"
        }"#;

    let parsed = parse_embeddings_response(body, 2, 2).unwrap();

    assert_eq!(parsed.embeddings, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
    assert_eq!(parsed.usage, None);
}

#[test]
fn parses_optional_provider_usage_when_present() {
    let body = r#"{
            "data": [
                {"embedding": [1.0, 2.0], "index": 0}
            ],
            "usage": {
                "prompt_tokens": 12,
                "total_tokens": 12,
                "cost": 0.000024
            }
        }"#;

    let parsed = parse_embeddings_response(body, 2, 1).unwrap();

    assert_eq!(parsed.embeddings, vec![vec![1.0, 2.0]]);
    assert_eq!(
        parsed.usage,
        Some(ProviderUsage {
            prompt_tokens: Some(12),
            total_tokens: Some(12),
            cost: Some(0.000024),
        })
    );
}

#[test]
fn ignores_empty_usage_object() {
    let body = r#"{
            "data": [
                {"embedding": [1.0, 2.0], "index": 0}
            ],
            "usage": {}
        }"#;

    let parsed = parse_embeddings_response(body, 2, 1).unwrap();

    assert_eq!(parsed.usage, None);
}

#[test]
fn rejects_dimension_mismatch() {
    let body = r#"{
            "data": [
                {"embedding": [1.0], "index": 0}
            ]
        }"#;

    let err = parse_embeddings_response(body, 2, 1).unwrap_err();

    assert!(err.contains("embedding dimension 1"));
}

#[test]
fn parses_base64_embeddings_response() {
    let body = r#"{
            "data": [
                {"embedding": "AACAPwAAAEA=", "index": 0}
            ]
        }"#;

    let parsed = parse_embeddings_response(body, 2, 1).unwrap();

    assert_eq!(parsed.embeddings, vec![vec![1.0, 2.0]]);
    assert_eq!(parsed.usage, None);
}

#[test]
fn rejects_invalid_base64_embeddings_response() {
    let body = r#"{
            "data": [
                {"embedding": "???", "index": 0}
            ]
        }"#;

    let err = parse_embeddings_response(body, 2, 1).unwrap_err();

    assert!(err.contains("invalid base64"));
}
