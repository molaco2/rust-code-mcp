//! Core `Chunker` engine: file/symbol chunking with overlap and module-path extraction.

use std::path::Path;

use super::types::{ChunkContext, ChunkId, ChunkSymbol, CodeChunk};

/// Code chunker that splits by symbols and adds context
pub struct Chunker {
    /// Overlap percentage (0.0 to 1.0)
    overlap_percentage: f64,
}

impl Chunker {
    /// Create a new chunker with default settings
    pub fn new() -> Self {
        Self {
            overlap_percentage: 0.2, // 20% overlap
        }
    }

    /// Create a chunker with custom overlap percentage
    pub fn with_overlap(overlap_percentage: f64) -> Self {
        Self {
            overlap_percentage: overlap_percentage.clamp(0.0, 0.5),
        }
    }

    /// Chunk a file based on its parse result
    pub fn chunk_file(
        &self,
        file_path: &Path,
        source: &str,
        symbols: &[ChunkSymbol],
        imports: &[String],
    ) -> Result<Vec<CodeChunk>, Box<dyn std::error::Error>> {
        let mut chunks = Vec::new();

        // Process each symbol
        for symbol in symbols {
            // Extract the code for this symbol
            let code = self.extract_symbol_code(source, symbol)?;

            // Create chunk context
            let context = ChunkContext {
                file_path: file_path.to_path_buf(),
                module_path: symbol.module_path.clone(),
                symbol_name: symbol.name.clone(),
                symbol_kind: symbol.kind.clone(),
                docstring: symbol.docstring.clone(),
                attributes: symbol.attributes.clone(),
                imports: imports.to_vec(),
                outgoing_calls: symbol.outgoing_calls.clone(),
                semantic_node_id: symbol.semantic_node_id.clone(),
                context_source: symbol.context_source,
                parent_symbol_name: None,
                split_part: None,
                split_total: None,
                line_start: symbol.start_line,
                line_end: symbol.end_line,
            };

            // Create the chunk
            let chunk = CodeChunk {
                id: ChunkId::new(),
                content: code,
                context,
                overlap_prev: None, // Will be filled in later
                overlap_next: None, // Will be filled in later
            };

            chunks.push(chunk);
        }

        // Add overlap between adjacent chunks
        self.add_overlap(&mut chunks);

        Ok(chunks)
    }

    /// Extract code for a specific symbol from source
    fn extract_symbol_code(
        &self,
        source: &str,
        symbol: &ChunkSymbol,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let Some(code) = source.get(symbol.start_byte..symbol.end_byte) else {
            return Err("symbol byte range is outside source".into());
        };
        Ok(code.to_string())
    }

    /// Extract module path from file path
    pub fn syntax_module_path(&self, file_path: &Path) -> Vec<String> {
        let mut parts = Vec::new();

        // Try to extract from "src/" onwards
        let mut found_src = false;
        for component in file_path.components() {
            if let Some(name) = component.as_os_str().to_str() {
                if name == "src" {
                    found_src = true;
                    parts.push("crate".to_string());
                    continue;
                }

                if found_src {
                    // Remove .rs extension
                    let clean_name = name.strip_suffix(".rs").unwrap_or(name);
                    if clean_name != "mod" {
                        parts.push(clean_name.to_string());
                    }
                }
            }
        }

        if parts.is_empty() {
            // Fallback: use filename
            if let Some(name) = file_path.file_stem().and_then(|s| s.to_str()) {
                parts.push(name.to_string());
            }
        }

        parts
    }

    /// Add overlap between adjacent chunks
    pub(super) fn add_overlap(&self, chunks: &mut [CodeChunk]) {
        for i in 0..chunks.len() {
            // Add overlap from previous chunk
            if i > 0 {
                let overlap = self.calculate_overlap(&chunks[i - 1].content, false);
                chunks[i].overlap_prev = overlap;
            }

            // Add overlap to next chunk
            if i < chunks.len() - 1 {
                let overlap = self.calculate_overlap(&chunks[i].content, true);
                chunks[i].overlap_next = overlap;
            }
        }
    }

    /// Calculate overlap text from a chunk
    /// If `from_end` is true, take from the end; otherwise from the beginning
    fn calculate_overlap(&self, content: &str, from_end: bool) -> Option<String> {
        let lines: Vec<&str> = content.lines().collect();
        let overlap_lines = ((lines.len() as f64) * self.overlap_percentage).ceil() as usize;

        if overlap_lines == 0 || lines.is_empty() {
            return None;
        }

        let overlap = if from_end {
            // Take last N lines for next chunk
            &lines[lines.len().saturating_sub(overlap_lines)..]
        } else {
            // Take first N lines from previous chunk
            &lines[..overlap_lines.min(lines.len())]
        };

        Some(overlap.join("\n"))
    }
}

impl Default for Chunker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "../tests/chunker_tests.rs"]
mod tests;
