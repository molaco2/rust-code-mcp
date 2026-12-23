
use super::*;
use crate::ChunkContextSource;
use std::path::PathBuf;

fn symbol(source: &str, name: &str, start: &str, end: &str) -> ChunkSymbol {
    let start_byte = source.find(start).unwrap();
    let end_byte = start_byte + source[start_byte..].find(end).unwrap() + end.len();
    ChunkSymbol {
        name: name.into(),
        kind: "function".into(),
        module_path: vec!["crate".into()],
        docstring: None,
        attributes: Vec::new(),
        start_line: source[..start_byte].lines().count(),
        end_line: source[..end_byte].lines().count(),
        start_byte,
        end_byte,
        outgoing_calls: Vec::new(),
        semantic_node_id: None,
        context_source: ChunkContextSource::SyntaxOnly,
    }
}

#[test]
fn test_chunker_creation() {
    let chunker = Chunker::new();
    assert_eq!(chunker.overlap_percentage, 0.2);

    let chunker = Chunker::with_overlap(0.3);
    assert_eq!(chunker.overlap_percentage, 0.3);

    // Test clamping
    let chunker = Chunker::with_overlap(0.8);
    assert_eq!(chunker.overlap_percentage, 0.5);
}

#[test]
fn test_extract_module_path() {
    let chunker = Chunker::new();

    let path = PathBuf::from("/home/user/project/src/parser/mod.rs");
    let module_path = chunker.syntax_module_path(&path);
    assert_eq!(module_path, vec!["crate", "parser"]);

    let path = PathBuf::from("/home/user/project/src/lib.rs");
    let module_path = chunker.syntax_module_path(&path);
    assert_eq!(module_path, vec!["crate", "lib"]);
}

#[test]
fn test_chunk_file() {
    let source = r#"
use std::collections::HashMap;

/// A test function
fn test_function() {
    helper();
}

fn helper() {
    println!("help");
}
        "#;

    let mut test = symbol(source, "test_function", "/// A test function", "}");
    test.docstring = Some("A test function".into());
    test.outgoing_calls = vec!["crate::helper".into()];
    let helper = symbol(source, "helper", "fn helper", "}");

    let chunker = Chunker::new();
    let chunks = chunker
        .chunk_file(
            Path::new("test.rs"),
            source,
            &[test, helper],
            &["std::collections::HashMap".into()],
        )
        .unwrap();

    // Should have chunks for both functions
    assert!(
        chunks.len() >= 2,
        "Expected at least 2 chunks, got {}",
        chunks.len()
    );

    // Find the test_function chunk
    let test_chunk = chunks
        .iter()
        .find(|c| c.context.symbol_name == "test_function");
    assert!(test_chunk.is_some(), "Should find test_function chunk");

    let test_chunk = test_chunk.unwrap();
    assert_eq!(test_chunk.context.symbol_kind, "function");
    assert!(test_chunk.context.docstring.is_some());
    assert!(
        test_chunk
            .context
            .imports
            .contains(&"std::collections::HashMap".to_string())
    );
    assert!(
        test_chunk
            .context
            .outgoing_calls
            .contains(&"crate::helper".to_string())
    );
}

#[test]
fn test_overlap() {
    let source = r#"
fn first() {
    line1();
    line2();
    line3();
}

fn second() {
    other();
}
        "#;

    let first = symbol(source, "first", "fn first", "}");
    let second = symbol(source, "second", "fn second", "}");

    let chunker = Chunker::with_overlap(0.2);
    let chunks = chunker
        .chunk_file(Path::new("test.rs"), source, &[first, second], &[])
        .unwrap();

    // Check that chunks have overlap
    if chunks.len() >= 2 {
        // First chunk should have overlap_next
        assert!(
            chunks[0].overlap_next.is_some(),
            "First chunk should have overlap_next"
        );

        // Second chunk should have overlap_prev
        assert!(
            chunks[1].overlap_prev.is_some(),
            "Second chunk should have overlap_prev"
        );
    }
}
