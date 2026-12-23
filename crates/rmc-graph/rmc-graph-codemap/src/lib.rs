//! Task-conditioned codemap response types and query-time algorithm.
//!
//! Split across six sibling files:
//!   - `model`: serializable response types (Codemap, CodemapNode, ...).
//!   - `seeds`: SeedHit DTO + seed resolution (override + search-hit) +
//!     path/span helpers.
//!   - `build`: build_codemap algorithm + pre-build freshness check.
//!   - `hierarchy`: filtered module-tree projection used by build_codemap.
//!   - `render`: mermaid + outline output formatting.
//!   - `snippet`: bounded source snippet extraction and span clamping.
//!
//! This crate is intentionally embedding-free: the optional embedding rerank
//! is injected through the [`EmbeddingReranker`] hook (implemented upstream
//! in `rmc-graph` behind its `semantic-embeddings` feature), so the normal
//! dependency tree stays zero-RA and engine-free.

mod build;
mod hierarchy;
mod model;
mod render;
mod seeds;
mod snippet;

#[cfg(test)]
mod test_support;

pub use build::{
    EmbeddingReranker, RerankOutcome, build_codemap, build_codemap_with_reranker,
    newest_source_mtime,
};
pub use model::*;
pub use render::{render_mermaid, render_outline};
pub use seeds::{
    ResolvedSearchSeeds, SeedHit, resolve_hit_to_item, resolve_hit_to_node,
    resolve_search_hits_to_node_scores,
};
