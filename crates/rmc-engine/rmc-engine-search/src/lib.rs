//! BM25 (lexical) search over code chunks, plus generic Reciprocal Rank Fusion.
//!
//! `fusion::rrf_fuse` is used downstream to fuse BM25 results with graph-KNN in
//! `NodeId` space.

mod bm25;
mod error;
pub mod fusion;
pub mod schema;

pub use bm25::{
    Bm25Search, DOCSTRING_FIELD_BOOST, QueryReading, SYMBOL_NAME_FIELD_BOOST, plain_query,
};
pub use error::SearchError;

// Re-export the chunk types so downstream crates can name the elements of
// `Bm25Search::search`'s `Vec<(ChunkId, f32, CodeChunk)>` without depending on
// `rmc-engine-chunker` directly.
pub use rmc_engine_chunker::{ChunkId, CodeChunk};

#[cfg(test)]
#[path = "../tests/lib_tests.rs"]
mod tests;
