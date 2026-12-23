
use super::*;

#[test]
fn test_indexer_config_for_codebase_size() {
    // Test small codebase
    let config = IndexerConfig::for_codebase_size(50_000, Path::new("./cache"));
    assert_eq!(config.core.gpu_batch_size, 32); // Qwen3-0.6B safe default with length bucketing
    assert_eq!(
        config.core.max_tokens_per_batch,
        DEFAULT_MAX_TOKENS_PER_BATCH
    );
    assert_eq!(config.core.chunk_target_tokens, DEFAULT_CHUNK_TARGET_TOKENS);
    assert_eq!(
        config.core.chunk_hard_max_tokens,
        DEFAULT_CHUNK_HARD_MAX_TOKENS
    );
    assert_eq!(config.tantivy.memory_budget_mb, 50);
    assert_eq!(config.tantivy.num_threads, 2);

    // Test medium codebase
    let config = IndexerConfig::for_codebase_size(500_000, Path::new("./cache"));
    assert_eq!(config.tantivy.memory_budget_mb, 100);
    assert_eq!(config.tantivy.num_threads, 4);

    // Test large codebase
    let config = IndexerConfig::for_codebase_size(2_000_000, Path::new("./cache"));
    assert_eq!(config.core.max_file_size, 15_000_000);
    assert_eq!(config.tantivy.memory_budget_mb, 200);
    assert_eq!(config.tantivy.num_threads, 8);
}

#[test]
fn test_default_configs() {
    let core = IndexerCoreConfig::default();
    assert_eq!(core.max_file_size, 10_000_000);
    assert_eq!(core.gpu_batch_size, 32); // Qwen3-0.6B safe default with length bucketing
    assert_eq!(core.max_tokens_per_batch, DEFAULT_MAX_TOKENS_PER_BATCH);
    assert_eq!(core.chunk_target_tokens, DEFAULT_CHUNK_TARGET_TOKENS);
    assert_eq!(core.chunk_hard_max_tokens, DEFAULT_CHUNK_HARD_MAX_TOKENS);

    let tantivy = TantivyConfig::default();
    assert_eq!(tantivy.memory_budget_mb, 50);
    assert_eq!(tantivy.num_threads, 2);
}

#[test]
fn cpu_embedding_profile_uses_smaller_chunk_defaults() {
    let profile = EmbeddingProfile::parse("local-cpu-small").unwrap();
    let core = IndexerCoreConfig::default().with_embedding_profile(profile);

    assert_eq!(core.chunk_target_tokens, 384);
    assert_eq!(core.chunk_hard_max_tokens, 512);
    assert_eq!(
        core.chunking_cache_salt(),
        "graph-chunks:v2:target384:hard512"
    );
}

#[test]
fn test_gpu_batch_size_override_parser() {
    assert_eq!(parse_gpu_batch_size_override("64").unwrap(), 64);
    assert_eq!(
        parse_gpu_batch_size_override("999").unwrap(),
        MAX_GPU_BATCH_SIZE
    );
    assert!(parse_gpu_batch_size_override("0").is_err());
    assert!(parse_gpu_batch_size_override("not-a-number").is_err());
}

#[test]
fn test_max_tokens_per_batch_override_parser() {
    assert_eq!(
        parse_max_tokens_per_batch_override("49152").unwrap(),
        49_152
    );
    assert_eq!(
        parse_max_tokens_per_batch_override("999999999").unwrap(),
        MAX_TOKENS_PER_BATCH
    );
    assert!(parse_max_tokens_per_batch_override("0").is_err());
    assert!(parse_max_tokens_per_batch_override("not-a-number").is_err());
}

#[test]
fn test_chunk_token_override_parser() {
    assert_eq!(parse_chunk_token_override("768").unwrap(), 768);
    assert_eq!(
        parse_chunk_token_override("999999").unwrap(),
        MAX_CHUNK_TOKENS
    );
    assert!(parse_chunk_token_override("0").is_err());
    assert!(parse_chunk_token_override("not-a-number").is_err());
}
