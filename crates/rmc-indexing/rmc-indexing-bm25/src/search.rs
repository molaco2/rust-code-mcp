//! Search-facing indexing facade.

use anyhow::{Context, Result};
use rmc_engine_search::Bm25Search;
use rmc_workspace_fs::ArtifactFs;

use super::tantivy_directory::open_index;

/// Open BM25 search for an existing Tantivy index.
pub fn open_bm25_search(root: ArtifactFs) -> Result<Bm25Search> {
    let index = open_index(root).context("Failed to open confined Tantivy index")?;

    Bm25Search::from_index(index)
        .map_err(|error| anyhow::anyhow!("Failed to create Bm25Search: {}", error))
}

#[cfg(test)]
#[path = "../tests/search_tests.rs"]
mod tests;
