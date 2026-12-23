//! Security module for preventing sensitive data from being indexed

pub(crate) use crate::secrets::SecretsScanner;

use glob::Pattern;
use std::path::Path;

/// Filter for sensitive files that should not be indexed
pub(crate) struct SensitiveFileFilter {
    excluded_patterns: Vec<Pattern>,
}

impl SensitiveFileFilter {
    /// Create a new filter with default exclusion patterns
    pub(crate) fn default() -> Self {
        let patterns = vec![
            // Environment files
            ".env",
            ".env.*",
            "**/.env.*",
            "*.env",
            // Credentials and secrets
            "**/secrets/**",
            "**/credentials/**",
            "**/.aws/**",
            "**/.ssh/**",
            "**/private_key*",
            "**/*.key",
            "**/*.pem",
            "**/*.p12",
            "**/*.pfx",
            // Configuration with potential secrets
            "**/config/database.yml",
            "**/config/secrets.yml",
            // Git and version control
            "**/.git/**",
            "**/.gitignore",
            // Build artifacts and dependencies
            "**/target/**",
            "**/node_modules/**",
            "**/.cargo/**",
            // Test fixtures that might contain fake secrets
            "**/fixtures/secrets/**",
            // Common secret files
            "**/*secret*",
            "**/*password*",
            "**/*credential*",
        ];

        Self {
            excluded_patterns: patterns
                .iter()
                .filter_map(|p| Pattern::new(p).ok())
                .collect(),
        }
    }

    /// Check if a file should be indexed
    ///
    /// Returns true if the file should be indexed, false if it should be excluded
    pub(crate) fn should_index(&self, path: &Path) -> bool {
        let path_str = path.to_string_lossy();

        for pattern in &self.excluded_patterns {
            if pattern.matches(&path_str) {
                tracing::debug!("Excluding sensitive file: {}", path_str);
                return false;
            }
        }

        true
    }
}

impl Default for SensitiveFileFilter {
    fn default() -> Self {
        Self::default()
    }
}

#[cfg(test)]
#[path = "../tests/security_tests.rs"]
mod tests;
