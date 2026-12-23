use super::*;
use rmc_engine_chunker::{ChunkContext, CodeChunk};
use std::path::PathBuf;

fn create_test_chunk(id: ChunkId, name: &str) -> CodeChunk {
    CodeChunk {
        id,
        content: format!("fn {}() {{}}", name),
        context: ChunkContext {
            file_path: PathBuf::from("test.rs"),
            module_path: vec!["crate".to_string()],
            symbol_name: name.to_string(),
            symbol_kind: "function".to_string(),
            docstring: None,
            attributes: vec![],
            imports: vec![],
            outgoing_calls: vec![],
            semantic_node_id: None,
            context_source: rmc_engine_chunker::ChunkContextSource::SyntaxOnly,
            parent_symbol_name: None,
            split_part: None,
            split_total: None,
            line_start: 1,
            line_end: 1,
        },
        overlap_prev: None,
        overlap_next: None,
    }
}

#[test]
fn test_bm25_search() {
    use tantivy::doc;

    // Create BM25 search
    let schema = crate::schema::ChunkSchema::new();
    let bm25_search =
        Bm25Search::from_index(tantivy::Index::create_in_ram(schema.schema())).unwrap();

    // Create test chunks and index them
    let chunk1_id = ChunkId::new();
    let chunk1 = create_test_chunk(chunk1_id, "async_function");
    let chunk1_json = serde_json::to_string(&chunk1).unwrap();

    let mut index_writer = bm25_search.index().writer(50_000_000).unwrap();
    let schema = bm25_search.schema();

    index_writer
        .add_document(doc!(
            schema.chunk_id => chunk1_id.to_string(),
            schema.content => chunk1.content.clone(),
            schema.symbol_name => chunk1.context.symbol_name.clone(),
            schema.symbol_kind => chunk1.context.symbol_kind.clone(),
            schema.file_path => chunk1.context.file_path.display().to_string(),
            schema.module_path => chunk1.context.module_path.join("::"),
            schema.docstring => chunk1.context.docstring.clone().unwrap_or_default(),
            schema.chunk_json => chunk1_json,
        ))
        .unwrap();

    index_writer.commit().unwrap();

    // Verify BM25 search works independently
    let mut bm25_search_mut = bm25_search.clone();
    bm25_search_mut.reload().unwrap();

    let results = bm25_search_mut.search("async", 10).unwrap();
    assert!(!results.is_empty());
    assert_eq!(results[0].0, chunk1_id);
}
