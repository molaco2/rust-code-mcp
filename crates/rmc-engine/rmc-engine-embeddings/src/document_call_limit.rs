//! How callers group documents into embedding calls.

use std::num::NonZeroUsize;

/// How many documents one `EmbeddingGenerator::embed_documents_with_usage` call
/// may carry for the active backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentCallLimit {
    /// In-process model: at most this many documents per call, because one call
    /// embeds its whole input at once and its memory grows with the input.
    PerCall(NonZeroUsize),
    /// Remote client: send every pending document in one call. The client
    /// already bounds in-flight requests (batch size × concurrency), so a
    /// caller-side cut only makes its request stream drain between calls.
    ClientBounded,
}

impl DocumentCallLimit {
    /// Documents per call when `pending` documents wait (never zero).
    #[must_use]
    pub fn documents_per_call(self, pending: usize) -> NonZeroUsize {
        match self {
            Self::PerCall(limit) => limit,
            Self::ClientBounded => NonZeroUsize::new(pending).unwrap_or(NonZeroUsize::MIN),
        }
    }
}

#[cfg(test)]
#[path = "../tests/document_call_limit_tests.rs"]
mod tests;
