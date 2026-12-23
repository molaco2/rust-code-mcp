use super::*;

fn identity_with_reserved_strings() -> EmbeddingIdentity {
    EmbeddingIdentity {
        runtime: EmbeddingRuntime::OpenRouter,
        model_id: "provider/model:with=reserved; chars\nnext".to_string(),
        dim: 1024,
        max_len: 4096,
        query: "input=query;document=doc\nwith spaces".to_string(),
    }
}

#[test]
fn round_trips_reserved_string_fields() {
    let identity = identity_with_reserved_strings();
    let encoded = identity.encode();
    let decoded = EmbeddingIdentity::decode(&encoded).unwrap();

    assert_eq!(decoded, identity);
}

#[test]
fn encoded_identity_uses_filesystem_safe_ascii() {
    let encoded = identity_with_reserved_strings().encode();

    assert!(encoded.bytes().all(|byte| {
        matches!(
            byte,
            b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'.'
                | b'_'
                | b'-'
                | b'%'
                | b';'
                | b'='
        )
    }));
}

#[test]
fn decode_is_order_independent() {
    let input = "emb;query=q;max=512;model=openrouter%2Fmodel;rt=openrouter;dim=384;v=2";
    let decoded = EmbeddingIdentity::decode(input).unwrap();

    assert_eq!(decoded.runtime, EmbeddingRuntime::OpenRouter);
    assert_eq!(decoded.model_id, "openrouter/model");
    assert_eq!(decoded.dim, 384);
    assert_eq!(decoded.max_len, 512);
    assert_eq!(decoded.query, "q");
}

#[test]
fn decode_rejects_malformed_input() {
    assert!(EmbeddingIdentity::decode("").is_err());
    assert!(EmbeddingIdentity::decode("bad;v=2").is_err());
    assert!(EmbeddingIdentity::decode("emb;v=2;rt=openrouter").is_err());
    assert!(
        EmbeddingIdentity::decode("emb;v=2;rt=openrouter;model=a;dim=1;max=2;query=%ZZ").is_err()
    );
    assert!(
        EmbeddingIdentity::decode("emb;v=2;rt=openrouter;model=a;dim=1;max=2;query=a;query=b")
            .is_err()
    );
}

#[test]
fn decode_rejects_unknown_schema_versions() {
    assert!(
        EmbeddingIdentity::decode("emb;v=3;rt=openrouter;model=a;dim=1;max=2;query=q").is_err()
    );
}

#[test]
fn display_keeps_one_encoding_layer_and_encode_keeps_the_stored_key() {
    let identity = EmbeddingIdentity {
        runtime: EmbeddingRuntime::LocalFastembedOnnxCpu,
        model_id: "Qdrant/bge-small-en-v1.5-onnx-Q".to_string(),
        dim: 384,
        max_len: 512,
        query: "prefix:Represent%20this%20sentence%3A%20".to_string(),
    };
    assert_eq!(
        identity.encode(),
        "emb;v=2;rt=local-fastembed-onnx-cpu;model=Qdrant%2Fbge-small-en-v1.5-onnx-Q;dim=384;max=512;query=prefix%3ARepresent%2520this%2520sentence%253A%2520"
    );
    let display = identity.display();
    assert_eq!(
        display,
        "emb;v=2;rt=local-fastembed-onnx-cpu;model=Qdrant/bge-small-en-v1.5-onnx-Q;dim=384;max=512;query=prefix:Represent%20this%20sentence%3A%20"
    );
    assert!(!display.contains("%25"));
}
