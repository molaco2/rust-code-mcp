use super::*;

#[test]
fn test_chunk_creation() {
    let chunk = CodeChunk {
        id: ChunkId::new(),
        content: "fn test() {}".to_string(),
        context: ChunkContext {
            file_path: PathBuf::from("test.rs"),
            module_path: vec!["crate".to_string()],
            symbol_name: "test".to_string(),
            symbol_kind: "function".to_string(),
            docstring: None,
            attributes: vec![],
            imports: vec![],
            outgoing_calls: vec![],
            semantic_node_id: None,
            context_source: ChunkContextSource::SyntaxOnly,
            parent_symbol_name: None,
            split_part: None,
            split_total: None,
            line_start: 1,
            line_end: 1,
        },
        overlap_prev: None,
        overlap_next: None,
    };

    assert_eq!(chunk.context.symbol_name, "test");
    assert_eq!(chunk.context.symbol_kind, "function");
}

#[test]
fn test_format_for_embedding() {
    let chunk = CodeChunk {
        id: ChunkId::new(),
        content: "fn test() {\n    println!(\"hello\");\n}".to_string(),
        context: ChunkContext {
            file_path: PathBuf::from("src/main.rs"),
            module_path: vec!["crate".to_string(), "main".to_string()],
            symbol_name: "test".to_string(),
            symbol_kind: "function".to_string(),
            docstring: Some("A test function".to_string()),
            attributes: vec!["#[must_use]".to_string()],
            imports: vec!["std::io".to_string()],
            outgoing_calls: vec!["println".to_string()],
            semantic_node_id: None,
            context_source: ChunkContextSource::SyntaxOnly,
            parent_symbol_name: None,
            split_part: None,
            split_total: None,
            line_start: 10,
            line_end: 12,
        },
        overlap_prev: None,
        overlap_next: None,
    };

    let formatted = chunk.format_for_embedding();

    assert!(formatted.contains("File: src/main.rs"));
    assert!(formatted.contains("lines 10-12"));
    assert!(formatted.contains("Module: crate::main"));
    assert!(formatted.contains("Symbol: test (function)"));
    assert!(formatted.contains("Purpose: A test function"));
    assert!(formatted.contains("Attributes: #[must_use]"));
    assert!(formatted.contains("Imports: std::io"));
    assert!(formatted.contains("Calls: println"));
    assert!(formatted.contains("fn test()"));
}
