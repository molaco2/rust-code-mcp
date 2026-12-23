
use super::*;
use rmc_engine_embedding_types::EmbeddingProfile;

fn estimate_counter(max_len: usize) -> EmbeddingTokenCounter {
    EmbeddingTokenCounter {
        inner: TokenCounterInner::Cl100kStyleEstimate,
        max_len,
    }
}

#[test]
fn caps_lengths_at_backend_max_len() {
    let counter = EmbeddingTokenCounter {
        inner: TokenCounterInner::HuggingFace(Tokenizer::new(
            tokenizers::models::wordlevel::WordLevel::default(),
        )),
        max_len: 3,
    };

    assert_eq!(
        counter.len_from_raw(5),
        EmbeddingTextLen {
            raw_tokens: 5,
            capped_tokens: 3,
        }
    );
    assert_eq!(
        counter.len_from_raw(2),
        EmbeddingTextLen {
            raw_tokens: 2,
            capped_tokens: 2,
        }
    );
}

#[test]
fn openrouter_text_embedding_3_large_uses_local_estimate_without_hf() {
    let backend = EmbeddingBackend::from_profile_name("openrouter-text-embedding-3-large").unwrap();
    assert_eq!(backend.tokenizer_model_id_opt(), None);

    let counter = EmbeddingTokenCounter::from_backend(&backend)
        .expect("local estimate must succeed without HuggingFace");
    assert!(counter.is_local_estimate());
    assert_eq!(counter.mode(), TokenCountMode::Cl100kStyleEstimate);
    assert_eq!(counter.max_len(), 8191);
}

#[test]
fn cl100k_style_estimate_handles_empty_utf8_code_and_long() {
    let counter = estimate_counter(32);

    let empty = counter.count("").unwrap();
    assert_eq!(empty.raw_tokens, 1);
    assert_eq!(empty.capped_tokens, 1);

    let utf8 = counter.count("café 日本語 🦀").unwrap();
    assert!(utf8.raw_tokens >= 1);
    assert_eq!(utf8.capped_tokens, utf8.raw_tokens.min(32));

    let code = counter
        .count("fn main() {\n    println!(\"hello\");\n}\n")
        .unwrap();
    assert!(code.raw_tokens >= 5);

    // 200 bytes → 50 tokens raw, capped at max_len=32
    let long = "a".repeat(200);
    let long_len = counter.count(&long).unwrap();
    assert_eq!(long_len.raw_tokens, 50);
    assert_eq!(long_len.capped_tokens, 32);
}

#[test]
fn cl100k_style_batch_and_cap_for_remote_limits() {
    let counter = estimate_counter(8191);
    let long = "a".repeat(40_000);
    let texts = ["", "abcd", "abcde", "fn foo() -> i32 { 1 }", long.as_str()];
    let lengths = counter.count_batch(&texts).unwrap();
    assert_eq!(lengths.len(), 5);
    assert_eq!(lengths[0].raw_tokens, 1);
    assert_eq!(lengths[1].raw_tokens, 1);
    assert_eq!(lengths[2].raw_tokens, 2);
    assert!(lengths[3].raw_tokens >= 1);
    // 40000/4 = 10000 raw, capped at 8191
    assert_eq!(lengths[4].raw_tokens, 10_000);
    assert_eq!(lengths[4].capped_tokens, 8191);
    // Remote batch planning uses capped_tokens.max(1) and stays under max_len
    for len in &lengths {
        assert!(len.capped_tokens <= 8191);
        assert!(len.capped_tokens >= 1 || len.raw_tokens == 0);
    }
}

#[test]
fn profile_without_tokenizer_and_not_openai_refuses_hf_fallback() {
    let profile = EmbeddingProfile {
        name: std::sync::Arc::from("dynamic-openrouter-unknown"),
        runtime: rmc_engine_embedding_types::EmbeddingRuntime::OpenRouter,
        model_id: std::sync::Arc::from("vendor/unknown-embedding"),
        tokenizer_model_id: None,
        dim: 768,
        max_len: 512,
        query_policy: rmc_engine_embedding_types::QueryPolicy::None,
        overlap_thresholds: None,
        chunk_target_tokens: 384,
        chunk_hard_max_tokens: 512,
        local_loader: None,
    };
    let backend = EmbeddingBackend::from_profile(profile);
    let err = match EmbeddingTokenCounter::from_backend(&backend) {
        Ok(_) => panic!("expected error when model id is not OpenAI and tokenizer is unset"),
        Err(e) => e,
    };
    let text = err.to_string();
    assert!(text.contains("no tokenizer_model_id"));
    assert!(text.contains("refusing to treat model id"));
}

#[test]
fn openai_model_id_prefix_selects_local_estimate() {
    let profile = EmbeddingProfile {
        name: std::sync::Arc::from("openrouter-text-embedding-3-small"),
        runtime: rmc_engine_embedding_types::EmbeddingRuntime::OpenRouter,
        model_id: std::sync::Arc::from("openai/text-embedding-3-small"),
        tokenizer_model_id: None,
        dim: 1536,
        max_len: 8191,
        query_policy: rmc_engine_embedding_types::QueryPolicy::InputType {
            document: std::sync::Arc::from("search_document"),
            query: std::sync::Arc::from("search_query"),
        },
        overlap_thresholds: None,
        chunk_target_tokens: 768,
        chunk_hard_max_tokens: 1024,
        local_loader: None,
    };
    let backend = EmbeddingBackend::from_profile(profile);
    let counter = EmbeddingTokenCounter::from_backend(&backend).unwrap();
    assert!(counter.is_local_estimate());
}

#[test]
fn cl100k_style_token_estimate_matches_documented_formula() {
    assert_eq!(cl100k_style_token_estimate(""), 1);
    assert_eq!(cl100k_style_token_estimate("abcd"), 1);
    assert_eq!(cl100k_style_token_estimate("abcde"), 2);
}
