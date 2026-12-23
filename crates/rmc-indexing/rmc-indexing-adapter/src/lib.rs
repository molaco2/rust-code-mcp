//! Indexing API facade for source preparation and confined BM25 indexing.

#![warn(unreachable_pub, dead_code)]

pub mod error;
pub use rmc_indexing_bm25::{incremental_service, indexing, metrics, monitoring, search};
pub use rmc_indexing_sources::project_paths;
