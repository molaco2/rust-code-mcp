//! Oversized-chunk and token-based splitting logic.
//!
//! Provides [`Chunker::split_oversized_chunks`] plus free helpers used to
//! decide which container chunks to elide and how to subdivide oversized
//! leaf chunks by line.

use super::chunker::Chunker;
use super::types::{ChunkId, ChunkSplitConfig, CodeChunk};

impl Chunker {
    /// Split or elide chunks whose formatted embedding text exceeds the target.
    ///
    /// Container chunks (`impl`, `module`, `trait`) are dropped when they are
    /// oversized and their child chunks already cover the useful semantic
    /// boundaries. Oversized leaf chunks are split by line ranges as a fallback.
    pub fn split_oversized_chunks<F>(
        &self,
        chunks: Vec<CodeChunk>,
        config: ChunkSplitConfig,
        token_count: F,
    ) -> Vec<CodeChunk>
    where
        F: Fn(&CodeChunk) -> Option<usize>,
    {
        if chunks.is_empty() {
            return chunks;
        }

        let token_counts: Vec<usize> = chunks
            .iter()
            .map(|chunk| token_count_or_estimate(chunk, &token_count))
            .collect();
        let mut skip_container = vec![false; chunks.len()];

        for (idx, chunk) in chunks.iter().enumerate() {
            if token_counts[idx] <= config.target_tokens
                || !is_container_kind(&chunk.context.symbol_kind)
            {
                continue;
            }

            let has_child = chunks
                .iter()
                .enumerate()
                .any(|(child_idx, child)| child_idx != idx && strictly_contains(chunk, child));
            if has_child {
                skip_container[idx] = true;
            }
        }

        let mut output = Vec::new();
        for (idx, chunk) in chunks.iter().enumerate() {
            if skip_container[idx] {
                continue;
            }

            let mut chunk = chunk.clone();
            if let Some(parent_idx) = nearest_skipped_parent(idx, &chunks, &skip_container) {
                chunk.context.parent_symbol_name =
                    Some(chunks[parent_idx].context.symbol_name.clone());
            }

            let count = token_count_or_estimate(&chunk, &token_count);
            if count > config.target_tokens {
                output.extend(self.split_leaf_chunk(chunk, config, &token_count));
            } else {
                output.push(chunk);
            }
        }

        for chunk in &mut output {
            chunk.overlap_prev = None;
            chunk.overlap_next = None;
        }
        self.add_overlap(&mut output);

        output
    }

    fn split_leaf_chunk<F>(
        &self,
        chunk: CodeChunk,
        config: ChunkSplitConfig,
        token_count: &F,
    ) -> Vec<CodeChunk>
    where
        F: Fn(&CodeChunk) -> Option<usize>,
    {
        let lines: Vec<&str> = chunk.content.lines().collect();
        if lines.len() <= 1 {
            return vec![chunk];
        }

        let mut parts = Vec::new();
        let mut part_start = 0usize;
        let mut current_lines: Vec<&str> = Vec::new();

        for (line_idx, line) in lines.iter().enumerate() {
            let mut candidate_lines = current_lines.clone();
            candidate_lines.push(*line);
            let candidate = make_part_chunk(
                &chunk,
                part_start,
                line_idx + 1,
                &candidate_lines.join("\n"),
            );
            let candidate_tokens = token_count_or_estimate(&candidate, token_count);

            if !current_lines.is_empty() && candidate_tokens > config.target_tokens {
                let content = current_lines.join("\n");
                parts.push(make_part_chunk(&chunk, part_start, line_idx, &content));
                part_start = line_idx;
                current_lines.clear();
            }

            current_lines.push(*line);
        }

        if !current_lines.is_empty() {
            let content = current_lines.join("\n");
            parts.push(make_part_chunk(&chunk, part_start, lines.len(), &content));
        }

        if parts.len() <= 1 {
            return vec![chunk];
        }

        let total = parts.len();
        for (idx, part) in parts.iter_mut().enumerate() {
            part.context.split_part = Some(idx + 1);
            part.context.split_total = Some(total);
        }

        parts
    }
}

fn make_part_chunk(
    source: &CodeChunk,
    start_line_offset: usize,
    end_line_offset: usize,
    content: &str,
) -> CodeChunk {
    let mut part = source.clone();
    part.id = ChunkId::new();
    part.content = content.to_string();
    part.context.line_start = source.context.line_start + start_line_offset;
    part.context.line_end = source.context.line_start + end_line_offset.saturating_sub(1);
    part.overlap_prev = None;
    part.overlap_next = None;
    part
}

fn token_count_or_estimate<F>(chunk: &CodeChunk, token_count: &F) -> usize
where
    F: Fn(&CodeChunk) -> Option<usize>,
{
    token_count(chunk)
        .unwrap_or_else(|| chunk.format_for_embedding().len().div_ceil(4))
        .max(1)
}

fn is_container_kind(symbol_kind: &str) -> bool {
    matches!(symbol_kind, "impl" | "module" | "trait")
}

fn strictly_contains(parent: &CodeChunk, child: &CodeChunk) -> bool {
    parent.context.file_path == child.context.file_path
        && parent.context.line_start <= child.context.line_start
        && parent.context.line_end >= child.context.line_end
        && (parent.context.line_start < child.context.line_start
            || parent.context.line_end > child.context.line_end)
}

fn nearest_skipped_parent(
    idx: usize,
    chunks: &[CodeChunk],
    skip_container: &[bool],
) -> Option<usize> {
    chunks
        .iter()
        .enumerate()
        .filter(|(parent_idx, parent)| {
            skip_container[*parent_idx]
                && *parent_idx != idx
                && strictly_contains(parent, &chunks[idx])
        })
        .min_by_key(|(_, parent)| parent.context.line_end - parent.context.line_start)
        .map(|(parent_idx, _)| parent_idx)
}

#[cfg(test)]
#[path = "../tests/split_tests.rs"]
mod tests;
