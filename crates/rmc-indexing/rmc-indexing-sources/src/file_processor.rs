//! File filtering and content security checks for confined indexing.

use crate::error::IndexingError;
use crate::security::{SecretsScanner, SensitiveFileFilter};
use std::path::Path;

pub(crate) struct FileProcessor {
    secrets_scanner: SecretsScanner,
    file_filter: SensitiveFileFilter,
    max_file_size: u64,
}

impl FileProcessor {
    pub(crate) fn new(max_file_size: u64) -> Self {
        Self {
            secrets_scanner: SecretsScanner::new(),
            file_filter: SensitiveFileFilter::default(),
            max_file_size,
        }
    }

    pub(crate) fn should_process_file(&self, file_path: &Path, size: u64) -> bool {
        if !self.file_filter.should_index(file_path) {
            tracing::warn!(file = %file_path.display(), "excluding sensitive file");
            return false;
        }
        if size > self.max_file_size {
            tracing::warn!(file = %file_path.display(), size, limit = self.max_file_size, "skipping large file");
            return false;
        }
        true
    }

    /// Reject secret-bearing content, naming the rule and line so a human can
    /// audit the decision. Findings only ever carry a rule id and a line
    /// number, never the matched text, so the reason is safe to log and to
    /// surface in the skip report.
    pub(crate) fn check_secrets(
        &self,
        file_path: &Path,
        content: &str,
    ) -> Result<(), IndexingError> {
        let findings = self.secrets_scanner.scan(content);
        let Some(first) = findings.first() else {
            return Ok(());
        };
        tracing::warn!(
            file = %file_path.display(),
            rule_id = first.rule_id,
            line = first.line,
            matches = findings.len(),
            "excluding file containing a secret pattern"
        );
        Err(IndexingError::PolicySkip(format!(
            "contains secrets: rule {} at line {}",
            first.rule_id, first.line
        )))
    }
}

#[cfg(test)]
#[path = "../tests/file_processor_tests.rs"]
mod tests;
