//! Data types for code chunks: identifiers, context, and split configuration.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

/// Whether semantic chunk context came from a checked graph or syntax alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkContextSource {
    Graph,
    #[default]
    SyntaxOnly,
}

/// One source-addressed item ready for chunk construction.
#[derive(Debug, Clone)]
pub struct ChunkSymbol {
    pub name: String,
    pub kind: String,
    pub module_path: Vec<String>,
    pub docstring: Option<String>,
    pub attributes: Vec<String>,
    pub start_line: usize,
    pub end_line: usize,
    pub start_byte: usize,
    pub end_byte: usize,
    pub outgoing_calls: Vec<String>,
    pub semantic_node_id: Option<String>,
    pub context_source: ChunkContextSource,
}

/// A unique identifier for a code chunk
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChunkId(Uuid);

impl ChunkId {
    /// Create a new random chunk ID
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Convert to string representation
    pub fn to_string(&self) -> String {
        self.0.to_string()
    }

    /// Parse from string representation
    pub fn from_string(s: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self(Uuid::parse_str(s)?))
    }
}

impl Default for ChunkId {
    fn default() -> Self {
        Self::new()
    }
}

/// Context information for a code chunk
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkContext {
    /// File path
    pub file_path: PathBuf,
    /// Module path (e.g., ["crate", "parser", "mod"])
    pub module_path: Vec<String>,
    /// Symbol that this chunk represents
    pub symbol_name: String,
    /// Kind of symbol
    pub symbol_kind: String,
    /// Documentation string
    pub docstring: Option<String>,
    /// Outer item attributes supplied by the graph; empty for syntax-only chunks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attributes: Vec<String>,
    /// Import statements in the file
    pub imports: Vec<String>,
    /// Functions this symbol calls
    pub outgoing_calls: Vec<String>,
    /// Checked graph identity for this item. Absent for standalone/stale syntax chunking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_node_id: Option<String>,
    /// Truthful provenance for imports, calls, module path, and semantic identity.
    #[serde(default)]
    pub context_source: ChunkContextSource,
    /// Parent symbol omitted or split to create this smaller chunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_symbol_name: Option<String>,
    /// One-based part number when a single symbol is line-split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_part: Option<usize>,
    /// Total number of parts when a single symbol is line-split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_total: Option<usize>,
    /// Line range in source file
    pub line_start: usize,
    pub line_end: usize,
}

/// A code chunk with content and context
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CodeChunk {
    /// Unique identifier
    pub id: ChunkId,
    /// The code content
    pub content: String,
    /// Rich context for this chunk
    pub context: ChunkContext,
    /// Overlap from previous chunk (for continuity)
    pub overlap_prev: Option<String>,
    /// Overlap to next chunk (for continuity)
    pub overlap_next: Option<String>,
}

impl CodeChunk {
    /// Format chunk for embedding using contextual retrieval approach
    ///
    /// This follows Anthropic's contextual retrieval pattern, which reduces
    /// retrieval errors by up to 49% by adding context to each chunk.
    pub fn format_for_embedding(&self) -> String {
        let mut parts = Vec::new();

        // File and location context
        parts.push(format!("// File: {}", self.context.file_path.display()));
        parts.push(format!(
            "// Location: lines {}-{}",
            self.context.line_start, self.context.line_end
        ));

        // Module context
        if !self.context.module_path.is_empty() {
            parts.push(format!(
                "// Module: {}",
                self.context.module_path.join("::")
            ));
        }

        // Symbol context
        parts.push(format!(
            "// Symbol: {} ({})",
            self.context.symbol_name, self.context.symbol_kind
        ));

        if let Some(ref parent) = self.context.parent_symbol_name {
            parts.push(format!("// Parent: {}", parent));
        }

        if let (Some(part), Some(total)) = (self.context.split_part, self.context.split_total) {
            parts.push(format!("// Chunk part: {}/{}", part, total));
        }

        // Documentation if available
        if let Some(ref doc) = self.context.docstring {
            parts.push(format!("// Purpose: {}", doc));
        }

        if !self.context.attributes.is_empty() {
            parts.push(format!(
                "// Attributes: {}",
                self.context
                    .attributes
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        // Import context (first 5 imports)
        if !self.context.imports.is_empty() {
            let imports_str = self
                .context
                .imports
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("// Imports: {}", imports_str));
        }

        // Call context (first 5 calls)
        if !self.context.outgoing_calls.is_empty() {
            let calls_str = self
                .context
                .outgoing_calls
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("// Calls: {}", calls_str));
        }

        // Add separator
        parts.push(String::new());

        // Add the actual code content
        parts.push(self.content.clone());

        parts.join("\n")
    }
}

/// Token limits for splitting oversized chunks before embedding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkSplitConfig {
    /// Preferred upper bound for formatted embedding text.
    pub target_tokens: usize,
    /// Hard upper bound; single-line chunks may still exceed this.
    pub hard_max_tokens: usize,
}

impl ChunkSplitConfig {
    pub fn new(target_tokens: usize, hard_max_tokens: usize) -> Self {
        let target_tokens = target_tokens.max(1);
        Self {
            target_tokens,
            hard_max_tokens: hard_max_tokens.max(target_tokens),
        }
    }
}

impl Default for ChunkSplitConfig {
    fn default() -> Self {
        Self::new(768, 1024)
    }
}

#[cfg(test)]
#[path = "../tests/types_tests.rs"]
mod tests;
