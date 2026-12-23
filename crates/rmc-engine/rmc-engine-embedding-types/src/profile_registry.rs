//! Built-in embedding profile lookup.

use super::profile::EmbeddingProfile;
use std::path::Path;

/// Resolve one built-in profile without granting filesystem or environment authority.
pub fn resolve_profile(name: &str, _project_root: &Path) -> Result<EmbeddingProfile, String> {
    EmbeddingProfile::parse(name)
}

#[cfg(test)]
#[path = "../tests/profile_registry_tests.rs"]
mod tests;
