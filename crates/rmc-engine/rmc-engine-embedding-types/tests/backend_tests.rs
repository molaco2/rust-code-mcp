use super::super::profile::QWEN3_CODE_QUERY_PREFIX;
use super::*;

fn profile(name: &str) -> EmbeddingProfile {
    EmbeddingProfile::parse(name).unwrap()
}

#[test]
fn default_backend_identity_and_profile_dimensions() {
    let default_backend = EmbeddingBackend::default();
    assert_eq!(default_backend.dim(), 1024);
    let identity = default_backend.identity();
    let decoded = EmbeddingIdentity::decode(&identity).unwrap();
    assert!(identity.starts_with("emb;v=2;"));
    assert_eq!(decoded.runtime, EmbeddingRuntime::LocalQwen3CandleCuda);
    assert_eq!(decoded.model_id, "Qwen/Qwen3-Embedding-0.6B");
    assert_eq!((decoded.dim, decoded.max_len), (1024, 1024));

    assert_eq!(
        EmbeddingBackend::from_profile(profile("local-cpu-small")).dim(),
        384
    );
    assert_eq!(
        EmbeddingBackend::from_profile(profile("local-gpu-small")).dim(),
        1024
    );
    assert_eq!(
        (
            Qwen3Variant::Embedding4B.dim(),
            Qwen3Variant::Embedding8B.dim()
        ),
        (2560, 4096)
    );
}

#[test]
fn query_policy_and_built_in_identity_roundtrip() {
    assert_eq!(
        EmbeddingBackend::from_profile(profile("local-gpu-small")).format_query("find parser"),
        "Instruct: Given a code search query, retrieve relevant code\nQuery: find parser"
    );
    assert_eq!(
        EmbeddingBackend::from_profile(profile("local-cpu-small")).format_query("find parser"),
        "Represent this sentence for searching relevant passages: find parser"
    );

    let mut identities = std::collections::HashSet::new();
    for built_in in EmbeddingProfile::built_in_profiles().iter().cloned() {
        let original = EmbeddingBackend::from_profile(built_in);
        let id = original.identity();
        assert!(identities.insert(id.clone()));
        let parsed = EmbeddingBackend::from_identity(&id).unwrap();
        assert_eq!(parsed.profile, original.profile);
        assert_eq!(
            (parsed.runtime, parsed.dim(), parsed.max_len),
            (original.runtime, original.dim(), original.max_len)
        );
    }
}

#[test]
fn from_identity_roundtrips_api_model_ids_with_reserved_chars() {
    let mut p = profile("local-cpu-small");
    p.name = arc("dynamic-openrouter");
    p.runtime = EmbeddingRuntime::OpenRouter;
    p.model_id = arc("provider/model:revision");
    (p.tokenizer_model_id, p.local_loader) = (None, None);
    (p.dim, p.max_len) = (1536, 8192);
    p.query_policy = QueryPolicy::InputType {
        document: arc("document=type;v1"),
        query: arc("query/type\nv1"),
    };
    let original = EmbeddingBackend::from_profile(p);
    let parsed = EmbeddingBackend::from_identity(&original.identity()).unwrap();
    assert_eq!(parsed.runtime, EmbeddingRuntime::OpenRouter);
    assert_eq!(parsed.model_id(), "provider/model:revision");
    assert_eq!((parsed.dim(), parsed.max_len), (1536, 8192));
    assert_eq!(parsed.profile.query_policy, original.profile.query_policy);
}

#[test]
fn from_identity_rejects_unknown_v2_local_model() {
    let identity = EmbeddingIdentity {
        runtime: EmbeddingRuntime::LocalQwen3CandleCuda,
        endpoint: None,
        model_id: "Qwen/Unknown".to_string(),
        dim: 1024,
        max_len: 1024,
        query: QueryPolicy::InstructionPrefix(arc(QWEN3_CODE_QUERY_PREFIX)).encode_tag(),
    }
    .encode();
    let err = EmbeddingBackend::from_identity(&identity).unwrap_err();
    let text = err.to_string();

    assert!(text.contains("unknown built-in model"));
    assert!(text.contains("rebuild the index"));
}

#[test]
fn from_identity_rejects_garbage_and_clamps_remote_bounds() {
    for raw in [
        "garbage",
        "fastembed-candle:Qwen3-Embedding-0.6B:dim1024:max1024:v2",
        "fastembed-onnx-cpu:BGESmallENV15Q:dim384:max512:v1",
        "openrouter:qwen/qwen3-embedding-8b:dim4096:max32768:v1",
    ] {
        let err = EmbeddingBackend::from_identity(raw).unwrap_err();
        assert!(
            err.to_string().contains("rebuild the index"),
            "{raw}: {err}"
        );
    }

    for bad in [
        "emb;v=2;rt=openrouter;model=;dim=8;max=64;query=none",
        "emb;v=2;rt=openrouter;model=%20;dim=8;max=64;query=none",
        "emb;v=2;rt=openrouter;model=m;dim=0;max=64;query=none",
        "emb;v=2;rt=openrouter;model=m;dim=16385;max=64;query=none",
        "emb;v=2;rt=openrouter;model=m;dim=8;max=0;query=none",
    ] {
        assert!(EmbeddingBackend::from_identity(bad).is_err(), "{bad}");
    }

    let small =
        EmbeddingBackend::from_identity("emb;v=2;rt=openrouter;model=m;dim=768;max=512;query=none")
            .unwrap();
    assert_eq!(
        (
            small.profile.chunk_target_tokens,
            small.profile.chunk_hard_max_tokens
        ),
        (512, 512)
    );
}

#[test]
fn display_identity_is_the_reader_form_of_the_stored_identity() {
    let backend = EmbeddingBackend::from_profile(profile("local-cpu-small"));
    let (stored, display) = (backend.identity(), backend.display_identity());
    assert!(stored.contains("%25") && !display.contains("%25"));
    assert_eq!(EmbeddingBackend::display_identity_of(&stored), display);
    assert_eq!(
        EmbeddingBackend::display_identity_of("legacy-identity"),
        "legacy-identity"
    );
    assert_eq!(
        EmbeddingBackend::from_identity(&stored).unwrap().identity(),
        stored
    );
}
