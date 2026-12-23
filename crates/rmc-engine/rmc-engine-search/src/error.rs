//! Search error types

use thiserror::Error;

/// Errors that can occur during search operations
#[derive(Error, Debug)]
pub enum SearchError {
    /// BM25 search failed
    #[error("BM25 search error: {0}")]
    Bm25(Box<dyn std::error::Error + Send>),

    /// No results found
    #[error("No results found")]
    NoResults,

    /// The query has no letter or digit, so BM25 has nothing to look up.
    #[error("the query has no search terms")]
    NoSearchTerms,

    /// Every term of the query is excluded; BM25 needs at least one included term.
    #[error("the query only excludes terms; a BM25 query needs at least one included term")]
    OnlyExclusions,
}
