//! Indexing error types

use thiserror::Error;

use rmc_engine_embeddings::EmbeddingError;

/// Errors that can occur during indexing operations
#[derive(Error, Debug)]
pub enum IndexingError {
    /// Intentional exclusion from the searchable row set.
    #[error("Policy skip: {0}")]
    PolicySkip(String),

    /// I/O error
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Embedding generation failed
    #[error("Embedding error: {0}")]
    Embedding(#[from] EmbeddingError),

    /// Parser or chunker error
    #[error("Parser error: {0}")]
    Parser(String),

    /// Metadata cache error
    #[error("Cache error: {0}")]
    Cache(String),
}
