use super::*;
use rmc_engine_embeddings::EmbeddingBackend;

#[test]
fn indexing_identity_ignores_backend_identity() {
    let path = Path::new("/tmp/rust-code-mcp-test");
    let chunking = "graph-chunks:v2:target768:hard1024";
    let mut alternate = EmbeddingBackend::default();
    alternate.max_len = 2048;

    assert_ne!(EmbeddingBackend::default().identity(), alternate.identity());
    assert_eq!(
        indexing_identity(path, chunking),
        tantivy_indexing_identity(path, chunking)
    );
}

#[test]
fn indexing_identity_changes_by_chunking() {
    let path = Path::new("/tmp/rust-code-mcp-test");

    assert_ne!(
        indexing_identity(path, "graph-chunks:v2:target768:hard1024"),
        indexing_identity(path, "graph-chunks:v2:target512:hard768")
    );
}

#[test]
fn active_bm25_chunking_identity_ignores_profile_chunk_defaults() {
    let path = Path::new("/tmp/rust-code-mcp-test");
    let local_cpu = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let openrouter = EmbeddingBackend::from_profile_name("openrouter-qwen3-8b").unwrap();
    let cpu_profile_chunking = IndexerCoreConfig::default()
        .with_embedding_profile(local_cpu.profile.clone())
        .chunking_cache_salt();
    let openrouter_profile_chunking = IndexerCoreConfig::default()
        .with_embedding_profile(openrouter.profile.clone())
        .chunking_cache_salt();
    let bm25_chunking = active_bm25_chunking_identity();

    assert_ne!(cpu_profile_chunking, openrouter_profile_chunking);

    assert_eq!(
        tantivy_indexing_identity(path, &bm25_chunking),
        tantivy_indexing_identity(path, &active_bm25_chunking_identity()),
    );
}

#[test]
fn tantivy_indexing_identity_changes_by_chunking() {
    let path = Path::new("/tmp/rust-code-mcp-test");

    assert_ne!(
        tantivy_indexing_identity(path, "graph-chunks:v2:target768:hard1024"),
        tantivy_indexing_identity(path, "graph-chunks:v2:target512:hard768")
    );
}
