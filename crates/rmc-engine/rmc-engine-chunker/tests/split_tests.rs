
use super::*;
use crate::types::{ChunkContext, ChunkId};
use std::path::PathBuf;

fn synthetic_chunk(name: &str, kind: &str, start: usize, end: usize) -> CodeChunk {
    let content = (start..=end)
        .map(|line| format!("line_{line}();"))
        .collect::<Vec<_>>()
        .join("\n");
    CodeChunk {
        id: ChunkId::new(),
        content,
        context: ChunkContext {
            file_path: PathBuf::from("src/lib.rs"),
            module_path: vec!["crate".to_string()],
            symbol_name: name.to_string(),
            symbol_kind: kind.to_string(),
            docstring: None,
            attributes: vec![],
            imports: vec![],
            outgoing_calls: vec![],
            semantic_node_id: None,
            context_source: crate::ChunkContextSource::SyntaxOnly,
            parent_symbol_name: None,
            split_part: None,
            split_total: None,
            line_start: start,
            line_end: end,
        },
        overlap_prev: None,
        overlap_next: None,
    }
}

#[test]
fn test_split_oversized_container_uses_child_chunks() {
    let chunker = Chunker::with_overlap(0.0);
    let parent = synthetic_chunk("impl Foo", "impl", 1, 12);
    let child_a = synthetic_chunk("a", "function", 2, 4);
    let child_b = synthetic_chunk("b", "function", 6, 8);

    let chunks = chunker.split_oversized_chunks(
        vec![parent, child_a, child_b],
        ChunkSplitConfig::new(5, 8),
        |chunk| Some(chunk.content.lines().count()),
    );

    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].context.symbol_name, "a");
    assert_eq!(
        chunks[0].context.parent_symbol_name.as_deref(),
        Some("impl Foo")
    );
    assert_eq!(chunks[1].context.symbol_name, "b");
    assert_eq!(
        chunks[1].context.parent_symbol_name.as_deref(),
        Some("impl Foo")
    );
}

#[test]
fn test_split_oversized_leaf_by_lines() {
    let chunker = Chunker::with_overlap(0.0);
    let leaf = synthetic_chunk("large_fn", "function", 10, 18);

    let chunks = chunker.split_oversized_chunks(vec![leaf], ChunkSplitConfig::new(3, 5), |chunk| {
        Some(chunk.content.lines().count())
    });

    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].context.line_start, 10);
    assert_eq!(chunks[0].context.line_end, 12);
    assert_eq!(chunks[0].context.split_part, Some(1));
    assert_eq!(chunks[0].context.split_total, Some(3));
    assert_eq!(chunks[2].context.line_start, 16);
    assert_eq!(chunks[2].context.line_end, 18);
}

#[test]
fn test_splitter_keeps_small_chunks_unchanged() {
    let chunker = Chunker::with_overlap(0.0);
    let leaf = synthetic_chunk("small_fn", "function", 1, 2);
    let id = leaf.id;

    let chunks = chunker.split_oversized_chunks(vec![leaf], ChunkSplitConfig::new(5, 8), |chunk| {
        Some(chunk.content.lines().count())
    });

    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].id, id);
    assert_eq!(chunks[0].context.split_part, None);
}
