//! Thread-safe error collection for parallel indexing.
//!
//! Provides cross-thread error tracking (`ErrorCollector`) and error
//! categorization (`ErrorCategory`, `ErrorDetail`, `categorize_error`).
//!
//! This is distinct from `error::IndexingError`, which is the
//! `thiserror` enum for hard indexing failures.

use rmc_indexing_sources::pipeline::IndexingError;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Category of indexing error
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ErrorCategory {
    /// Intentional product-policy exclusion (for example secret-bearing content).
    PolicySkip,
    /// Permanent error (permission denied, invalid UTF-8)
    Permanent,
    /// Transient error (network timeout, would block)
    Transient,
}

/// Details of a single indexing error
#[derive(Debug, Clone)]
pub(crate) struct ErrorDetail {
    /// Path to the file that failed
    pub(crate) file_path: PathBuf,
    /// Category of the error
    pub(crate) category: ErrorCategory,
    /// Error message
    pub(crate) message: String,
}

/// Thread-safe collector for indexing errors
#[derive(Clone)]
pub(crate) struct ErrorCollector {
    errors: Arc<Mutex<Vec<ErrorDetail>>>,
}

impl ErrorCollector {
    /// Create a new error collector
    pub(crate) fn new() -> Self {
        Self {
            errors: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Record an error
    pub(crate) fn record(&self, error: ErrorDetail) {
        self.errors.lock().unwrap().push(error);
    }

    /// Get all collected errors
    pub(crate) fn get_errors(&self) -> Vec<ErrorDetail> {
        self.errors.lock().unwrap().clone()
    }
}

impl Default for ErrorCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// Keep deliberate exclusions distinct from failures that must be retried.
pub(crate) fn categorize_error(error: &IndexingError) -> ErrorCategory {
    if matches!(error, IndexingError::PolicySkip(_)) {
        return ErrorCategory::PolicySkip;
    }
    let error_str = error.to_string().to_lowercase();

    // Permanent errors
    if error_str.contains("permission denied")
        || error_str.contains("not found")
        || error_str.contains("invalid utf")
        || error_str.contains("is a directory")
    {
        return ErrorCategory::Permanent;
    }

    // Default to transient
    ErrorCategory::Transient
}

#[cfg(test)]
#[path = "../tests/error_collection_tests.rs"]
mod tests;
