//! Exact semantic retrieval, overlap queries, and codemap reranking.

#[cfg(test)]
use rmc_graph_similarity_embeddings::input;
use rmc_graph_similarity_embeddings::{cache, math, verified_cache};

mod derived;
pub mod knn;
pub mod model;
pub mod reranker;
pub mod semantic;

#[cfg(test)]
#[path = "../tests/role_fixture.rs"]
pub(crate) mod role_fixture;
