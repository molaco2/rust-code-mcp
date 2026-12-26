//! Immutable embedding profile registry combining built-ins and custom
//! profiles.

use thiserror::Error;

use super::backend::EmbeddingBackend;
use super::profile::EmbeddingProfile;

/// Typed validation and lookup errors for [`ProfileRegistry`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProfileRegistryError {
    #[error("invalid embedding profile name `{name}`")]
    InvalidProfileName { name: String },
    #[error("custom embedding profile `{name}` cannot shadow a built-in local profile")]
    ReservedBuiltInName { name: String },
    #[error("duplicate custom embedding profile `{name}`")]
    DuplicateProfileName { name: String },
    #[error("unknown embedding profile: {name}; expected one of: {accepted}")]
    UnknownProfile { name: String, accepted: String },
}

/// Immutable registry resolving built-in and host-configured embedding
/// profiles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileRegistry {
    custom: Vec<EmbeddingProfile>,
}

impl ProfileRegistry {
    /// Construct a registry after validating custom profile names and
    /// collisions.
    pub fn from_custom(profiles: Vec<EmbeddingProfile>) -> Result<Self, ProfileRegistryError> {
        use ProfileRegistryError as E;
        let mut custom: Vec<EmbeddingProfile> = Vec::with_capacity(profiles.len());
        for profile in profiles {
            let name = profile.name().to_owned();
            if EmbeddingProfile::is_reserved_built_in_name(&name) {
                return Err(E::ReservedBuiltInName { name });
            }
            if !is_valid_profile_name(&name) {
                return Err(E::InvalidProfileName { name });
            }
            if custom.iter().any(|p| p.name() == name) {
                return Err(E::DuplicateProfileName { name });
            }
            custom.push(profile);
        }
        Ok(Self { custom })
    }

    /// Resolve a custom or built-in profile by case-insensitive name.
    pub fn resolve(&self, name: &str) -> Result<EmbeddingProfile, ProfileRegistryError> {
        let requested = name.to_ascii_lowercase();
        if let Some(profile) = self.custom.iter().find(|p| p.name() == requested) {
            return Ok(profile.clone());
        }
        EmbeddingProfile::parse(name).map_err(|_| ProfileRegistryError::UnknownProfile {
            name: name.to_owned(),
            accepted: self.accepted_names().join(", "),
        })
    }

    #[must_use]
    pub fn accepted_names(&self) -> Vec<&str> {
        EmbeddingProfile::built_in_profiles()
            .iter()
            .chain(&self.custom)
            .map(EmbeddingProfile::name)
            .collect()
    }

    #[must_use]
    pub fn name_for_identity(&self, identity: &str) -> Option<&str> {
        self.custom
            .iter()
            .chain(EmbeddingProfile::built_in_profiles())
            .find(|p| EmbeddingBackend::from_profile((*p).clone()).identity() == identity)
            .map(EmbeddingProfile::name)
    }

    #[must_use]
    pub fn has_custom_profiles(&self) -> bool {
        !self.custom.is_empty()
    }
}

fn is_valid_profile_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

#[cfg(test)]
#[path = "../tests/profile_registry_tests.rs"]
mod tests;
