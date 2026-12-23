
use super::super::profile::QWEN3_CODE_QUERY_PREFIX;
use super::*;

fn profile(name: &str) -> EmbeddingProfile {
    EmbeddingProfile::parse(name).unwrap()
}

#[test]
fn default_backend_dim_is_1024() {
    assert_eq!(EmbeddingBackend::default().dim(), 1024);
}

#[test]
fn default_backend_identity_uses_v2_codec() {
    let identity = EmbeddingBackend::default().identity();
    let decoded = EmbeddingIdentity::decode(&identity).unwrap();

    assert!(identity.starts_with("emb;v=2;"));
    assert_eq!(decoded.runtime, EmbeddingRuntime::LocalQwen3CandleCuda);
    assert_eq!(decoded.model_id, "Qwen/Qwen3-Embedding-0.6B");
    assert_eq!(decoded.dim, 1024);
    assert_eq!(decoded.max_len, 1024);
}

#[test]
fn profile_dimensions_match_expected_values() {
    assert_eq!(
        EmbeddingBackend::from_profile(profile("local-cpu-small")).dim(),
        384
    );
    assert_eq!(
        EmbeddingBackend::from_profile(profile("openrouter-qwen3-8b")).dim(),
        4096
    );
    assert_eq!(
        EmbeddingBackend::from_profile(profile("openrouter-text-embedding-3-large")).dim(),
        3072
    );
    assert_eq!(Qwen3Variant::Embedding4B.dim(), 2560);
    assert_eq!(Qwen3Variant::Embedding8B.dim(), 4096);
}

#[test]
fn openrouter_openai_profile_has_no_hf_tokenizer_repo() {
    let backend = EmbeddingBackend::from_profile(profile("openrouter-text-embedding-3-large"));
    assert_eq!(backend.tokenizer_model_id_opt(), None);
    // model_id must not be treated as a HuggingFace repo for tokenizer fetch
    assert_eq!(backend.model_id(), "openai/text-embedding-3-large");

    let qwen = EmbeddingBackend::from_profile(profile("openrouter-qwen3-8b"));
    assert_eq!(
        qwen.tokenizer_model_id_opt(),
        Some("Qwen/Qwen3-Embedding-8B")
    );
}

#[test]
fn identities_are_unique_by_profile() {
    let mut identities = std::collections::HashSet::new();

    for profile in EmbeddingProfile::built_in_profiles().iter().cloned() {
        assert!(identities.insert(EmbeddingBackend::from_profile(profile).identity()));
    }
}

#[test]
fn openrouter_voyage_code_4_identity_is_distinct_and_roundtrips() {
    let voyage = EmbeddingBackend::from_profile(profile("openrouter-voyage-code-4"));
    let identity = voyage.identity();

    for other in EmbeddingProfile::built_in_profiles().iter().cloned() {
        if other.name() != "openrouter-voyage-code-4" {
            assert_ne!(EmbeddingBackend::from_profile(other).identity(), identity);
        }
    }

    let parsed = EmbeddingBackend::from_identity(&identity).unwrap();
    assert_eq!(parsed.profile, voyage.profile);
    assert_eq!(parsed.profile.name(), "openrouter-voyage-code-4");
    assert_eq!(
        parsed.tokenizer_model_id_opt(),
        Some("voyageai/voyage-code-4")
    );
}

#[test]
fn query_policy_is_profile_aware() {
    assert_eq!(
        EmbeddingBackend::from_profile(profile("local-gpu-small")).format_query("find parser"),
        "Instruct: Given a code search query, retrieve relevant code\nQuery: find parser"
    );
    assert_eq!(
        EmbeddingBackend::from_profile(profile("local-cpu-small")).format_query("find parser"),
        "Represent this sentence for searching relevant passages: find parser"
    );
}

#[test]
fn from_identity_roundtrip_default() {
    let original = EmbeddingBackend::default();
    let parsed = EmbeddingBackend::from_identity(&original.identity()).unwrap();
    assert_eq!(parsed.profile, original.profile);
    assert_eq!(parsed.max_len, original.max_len);
}

#[test]
fn from_identity_roundtrip_4b() {
    let original = EmbeddingBackend::from_qwen3_variant(Qwen3Variant::Embedding4B);
    let parsed = EmbeddingBackend::from_identity(&original.identity()).unwrap();
    assert_eq!(parsed.profile, original.profile);
    assert_eq!(parsed.max_len, original.max_len);
}

#[test]
fn from_identity_roundtrip_cpu_profile() {
    let original = EmbeddingBackend::from_profile(profile("local-cpu-small"));
    let parsed = EmbeddingBackend::from_identity(&original.identity()).unwrap();
    assert_eq!(parsed.profile, original.profile);
    assert_eq!(parsed.max_len, original.max_len);
}

#[test]
fn from_identity_roundtrip_openrouter_profile() {
    let original = EmbeddingBackend::from_profile(profile("openrouter-qwen3-8b"));
    let parsed = EmbeddingBackend::from_identity(&original.identity()).unwrap();
    assert_eq!(parsed.runtime, original.runtime);
    assert_eq!(parsed.model_id(), original.model_id());
    assert_eq!(parsed.dim(), original.dim());
    assert_eq!(parsed.max_len, original.max_len);
    assert_eq!(parsed.profile.query_policy, original.profile.query_policy);
}

#[test]
fn from_identity_roundtrips_all_built_in_profiles() {
    for profile in EmbeddingProfile::built_in_profiles().iter().cloned() {
        let original = EmbeddingBackend::from_profile(profile);
        let parsed = EmbeddingBackend::from_identity(&original.identity()).unwrap();

        assert_eq!(parsed.runtime, original.runtime);
        assert_eq!(parsed.model_id(), original.model_id());
        assert_eq!(parsed.dim(), original.dim());
        assert_eq!(parsed.max_len, original.max_len);
        assert_eq!(parsed.profile.query_policy, original.profile.query_policy);
    }
}

#[test]
fn from_identity_roundtrips_api_model_ids_with_reserved_chars() {
    let profile = EmbeddingProfile {
        name: arc("dynamic-openrouter"),
        runtime: EmbeddingRuntime::OpenRouter,
        model_id: arc("provider/model:revision"),
        tokenizer_model_id: None,
        dim: 1536,
        max_len: 8192,
        query_policy: QueryPolicy::InputType {
            document: arc("document=type;v1"),
            query: arc("query/type\nv1"),
        },
        overlap_thresholds: None,
        chunk_target_tokens: 768,
        chunk_hard_max_tokens: 1024,
        local_loader: None,
    };
    let original = EmbeddingBackend::from_profile(profile);
    let parsed = EmbeddingBackend::from_identity(&original.identity()).unwrap();

    assert_eq!(parsed.runtime, EmbeddingRuntime::OpenRouter);
    assert_eq!(parsed.model_id(), "provider/model:revision");
    assert_eq!(parsed.dim(), 1536);
    assert_eq!(parsed.max_len, 8192);
    assert_eq!(parsed.profile.query_policy, original.profile.query_policy);
}

#[test]
fn from_identity_accepts_legacy_identities() {
    let default = "fastembed-candle:Qwen3-Embedding-0.6B:dim1024:max1024:v2";
    let cpu = "fastembed-onnx-cpu:BGESmallENV15Q:dim384:max512:v1";
    let openrouter = "openrouter:qwen/qwen3-embedding-8b:dim4096:max32768:v1";
    let openrouter_openai = "openrouter:openai/text-embedding-3-large:dim3072:max8191:v1";

    assert_eq!(
        EmbeddingBackend::from_identity(default)
            .unwrap()
            .profile
            .name(),
        "local-gpu-small"
    );
    assert_eq!(
        EmbeddingBackend::from_identity(cpu).unwrap().profile.name(),
        "local-cpu-small"
    );
    assert_eq!(
        EmbeddingBackend::from_identity(openrouter)
            .unwrap()
            .profile
            .name(),
        "openrouter-qwen3-8b"
    );
    assert_eq!(
        EmbeddingBackend::from_identity(openrouter_openai)
            .unwrap()
            .profile
            .name(),
        "openrouter-text-embedding-3-large"
    );
}

#[test]
fn from_identity_rejects_unknown_v2_local_model() {
    let identity = EmbeddingIdentity {
        runtime: EmbeddingRuntime::LocalQwen3CandleCuda,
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
fn from_identity_rejects_garbage() {
    assert!(EmbeddingBackend::from_identity("garbage").is_err());
    assert!(
        EmbeddingBackend::from_identity("fastembed-candle:Qwen3-Embedding-0.6B:dim999:max2048:v2")
            .is_err()
    );
    assert!(
        EmbeddingBackend::from_identity("fastembed-candle:Qwen3-Embedding-0.6B:dim1024:max1024:v1")
            .is_err()
    );
}

#[test]
fn display_identity_is_the_reader_form_of_the_stored_identity() {
    let backend = EmbeddingBackend::from_profile(profile("local-cpu-small"));
    let stored = backend.identity();
    let display = backend.display_identity();
    assert!(stored.contains("%25"), "the stored key keeps both layers: {stored}");
    assert!(!display.contains("%25"), "the reader form has one layer: {display}");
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
