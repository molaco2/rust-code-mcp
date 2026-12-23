//! Admitted-source parsing, chunking, security and workspace cache identities.

#![warn(unreachable_pub, dead_code)]

mod error;
mod file_processor;
mod graph_chunks;
mod identity;
mod indexer_core;
mod memory;
pub mod project_paths;
mod secrets;
mod security;

pub use indexer_core::{EditionSource, SuppliedEditions, cargo_metadata_runs};
pub use memory::MemoryMonitor;

/// Source-processing contracts used by the confined BM25 pipeline.
#[doc(hidden)]
pub mod pipeline {
    pub use crate::error::IndexingError;
    pub use crate::indexer_core::{IndexerCore, ProcessedFile};
}
