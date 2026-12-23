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

    let openrouter = EmbeddingProfile::parse("openrouter-qwen3-8b").unwrap();
    assert_eq!(openrouter.model_id.as_ref(), "qwen/qwen3-embedding-8b");
    assert_eq!(
        openrouter.tokenizer_model_id.as_deref(),
        Some("Qwen/Qwen3-Embedding-8B")
    );

    let openrouter_openai = EmbeddingProfile::parse("openrouter-text-embedding-3-large").unwrap();
    assert_eq!(
        openrouter_openai.model_id.as_ref(),
        "openai/text-embedding-3-large"
    );
    assert_eq!(openrouter_openai.tokenizer_model_id, None);
    assert_eq!(openrouter_openai.dim, 3072);
    assert_eq!(openrouter_openai.max_len, 8191);
}

#[test]
fn profile_parse_accepts_explicit_profiles() {
    assert_eq!(
        EmbeddingProfile::parse("local-gpu-small").unwrap().name(),
        "local-gpu-small"
    );
    assert_eq!(
        EmbeddingProfile::parse("local-cpu-small").unwrap().name(),
        "local-cpu-small"
    );
    assert_eq!(
        EmbeddingProfile::parse("openrouter-qwen3-8b")
            .unwrap()
            .name(),
        "openrouter-qwen3-8b"
    );
    assert_eq!(
        EmbeddingProfile::parse("openrouter-text-embedding-3-large")
            .unwrap()
            .name(),
        "openrouter-text-embedding-3-large"
    );
}

#[test]
fn profile_parse_accepts_legacy_aliases() {
    assert_eq!(
        EmbeddingProfile::parse("qwen3-local-gpu-small")
            .unwrap()
            .name(),
        "local-gpu-small"
    );
    assert_eq!(
        EmbeddingProfile::parse("bge-small-cpu").unwrap().name(),
        "local-cpu-small"
    );
    assert_eq!(
        EmbeddingProfile::parse("qwen3-8b-openrouter")
            .unwrap()
            .name(),
        "openrouter-qwen3-8b"
    );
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
fn openrouter_profile_uses_input_type_policy() {
    for name in ["openrouter-qwen3-8b", "openrouter-text-embedding-3-large"] {
        let profile = EmbeddingProfile::parse(name).unwrap();

        assert_eq!(
            profile.query_policy.input_types(),
            Some(("search_document", "search_query"))
        );
        assert_eq!(
            profile.query_policy.format_query("find parser"),
            "find parser"
        );
    }
}

#[test]
fn openrouter_voyage_code_4_profile_values() {
    let voyage = EmbeddingProfile::parse("openrouter-voyage-code-4").unwrap();

    assert_eq!(voyage.name(), "openrouter-voyage-code-4");
    assert_eq!(voyage.runtime, EmbeddingRuntime::OpenRouter);
    assert_eq!(voyage.model_id.as_ref(), "voyageai/voyage-code-4");
    assert_eq!(
        voyage.tokenizer_model_id.as_deref(),
        Some("voyageai/voyage-code-4")
    );
    assert_eq!(voyage.dim, 1024);
    assert_eq!(voyage.max_len, 32_000);
    assert_eq!(voyage.chunk_target_tokens, 768);
    assert_eq!(voyage.chunk_hard_max_tokens, 1024);
    assert_eq!(voyage.local_loader, None);
    assert_eq!(
        voyage.query_policy.input_types(),
        Some(("document", "query"))
    );
    assert_eq!(
        voyage.query_policy.format_query("find parser"),
        "find parser"
    );
    assert!(EmbeddingProfile::accepted_names().contains("openrouter-voyage-code-4"));
}

#[test]
fn accepted_names_lists_every_built_in_profile() {
    let accepted = EmbeddingProfile::accepted_names();

    for profile in EmbeddingProfile::built_in_profiles() {
        assert!(
            accepted.split(", ").any(|name| name == profile.name()),
            "accepted_names() is missing `{}`",
            profile.name()
        );
    }
    assert_eq!(
        accepted.split(", ").count(),
        EmbeddingProfile::built_in_profiles().len()
    );
}

#[test]
fn qwen3_variant_dims() {
    assert_eq!(Qwen3Variant::Embedding0_6B.dim(), 1024);
    assert_eq!(Qwen3Variant::Embedding4B.dim(), 2560);
    assert_eq!(Qwen3Variant::Embedding8B.dim(), 4096);
}

#[test]
fn only_the_measured_voyage_profile_has_overlap_cutoffs() {
    for profile in EmbeddingProfile::built_in_profiles() {
        let expected =
            (profile.name.as_ref() == "openrouter-voyage-code-4").then_some(OverlapThresholds {
                baseline_milli: 940,
                duplicate_milli: 970,
                family_milli: 955,
                similar_to_strong_milli: 930,
            });
        assert_eq!(profile.overlap_thresholds, expected, "{}", profile.name);
        if let Some(t) = profile.overlap_thresholds {
            assert!(t.baseline_milli <= t.family_milli && t.family_milli <= t.duplicate_milli);
        }
    }
}

#[test]
fn overlap_cutoffs_come_from_the_profile_or_the_loader_rule() {
    use super::super::backend::EmbeddingBackend;
    let voyage = EmbeddingBackend::from_profile_name("openrouter-voyage-code-4").unwrap();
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
