//! Confined Tantivy indexing, source-state publication and search monitoring.

#![warn(unreachable_pub, dead_code)]

mod error_collection;
mod health;
pub mod incremental_service;
pub mod indexing;
pub mod metrics;
pub mod monitoring;
pub mod search;
mod tantivy_adapter;
mod tantivy_directory;
#[cfg(test)]
mod test_support;
mod unified;
mod unified_parallel;
