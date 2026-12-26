use super::*;

#[test]
fn built_in_profile_data_matches_previous_values() {
    let local_gpu = EmbeddingProfile::parse("local-gpu-small").unwrap();
    assert_eq!(local_gpu.model_id.as_ref(), "Qwen/Qwen3-Embedding-0.6B");
    assert_eq!(local_gpu.max_len, 1024);
    assert_eq!(local_gpu.chunk_target_tokens, 768);
    assert_eq!(local_gpu.chunk_hard_max_tokens, 1024);

    let local_cpu = EmbeddingProfile::parse("local-cpu-small").unwrap();
    assert_eq!(
        local_cpu.model_id.as_ref(),
        "Qdrant/bge-small-en-v1.5-onnx-Q"
    );
    assert_eq!(local_cpu.dim, 384);
    assert_eq!(local_cpu.max_len, 512);
}

#[test]
fn profile_parse_accepts_explicit_profiles() {
    for name in [
        "local-gpu-small",
        "local-cpu-small",
        "local-qwen3-4b",
        "local-qwen3-8b",
    ] {
        assert_eq!(EmbeddingProfile::parse(name).unwrap().name(), name);
    }
    for rejected in [
        "openrouter-voyage-code-4",
        "openrouter-qwen3-8b",
        "openrouter-text-embedding-3-large",
        "qwen3-local-gpu-small",
        "bge-small-cpu",
        "qwen3-8b-openrouter",
    ] {
        assert!(EmbeddingProfile::parse(rejected).is_err(), "{rejected}");
    }
}

#[test]
fn query_policy_tags_roundtrip() {
    let policies = [
        QueryPolicy::InstructionPrefix(arc("prefix /:=;\n")),
        QueryPolicy::InputType {
            document: arc("doc=type;v1"),
            query: arc("query/type\nv1"),
        },
        QueryPolicy::None,
    ];

    for policy in policies {
        let tag = policy.encode_tag();
        let decoded = QueryPolicy::decode_tag(&tag).unwrap();
        assert_eq!(decoded, policy);
    }
}

#[test]
fn accepted_names_lists_every_built_in_profile() {
    let accepted = EmbeddingProfile::accepted_names();
    for profile in EmbeddingProfile::built_in_profiles() {
        assert!(accepted.split(", ").any(|name| name == profile.name()));
    }
    assert_eq!(
        accepted.split(", ").count(),
        EmbeddingProfile::built_in_profiles().len()
    );
}

#[test]
fn overlap_cutoffs_come_from_the_profile_or_the_loader_rule() {
    use super::super::backend::EmbeddingBackend;
    let mut calibrated = EmbeddingProfile::parse("local-gpu-small").unwrap();
    calibrated.name = arc("custom-voyage");
    calibrated.runtime = EmbeddingRuntime::OpenRouter;
    calibrated.local_loader = None;
    calibrated.overlap_thresholds = Some(OverlapThresholds {
        baseline_milli: 940,
        duplicate_milli: 970,
        family_milli: 955,
        similar_to_strong_milli: 930,
    });
    let voyage = EmbeddingBackend::from_profile(calibrated);
    assert!((voyage.semantic_overlap_threshold() - 0.94).abs() < 1e-6);
    assert!((voyage.duplicate_pairs_threshold().unwrap() - 0.97).abs() < 1e-6);
    assert!((voyage.family_threshold().unwrap() - 0.955).abs() < 1e-6);

    let local = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    assert!((local.semantic_overlap_threshold() - 0.80).abs() < 1e-6);
    assert_eq!(local.duplicate_pairs_threshold(), None);
    assert_eq!(local.family_threshold(), None);

    // The cutoffs are not part of the embedding identity: changing them re-embeds nothing.
    let mut changed = voyage.profile.clone();
    changed.overlap_thresholds = None;
    assert_eq!(
        EmbeddingBackend::from_profile(changed).identity(),
        voyage.identity()
    );
}
