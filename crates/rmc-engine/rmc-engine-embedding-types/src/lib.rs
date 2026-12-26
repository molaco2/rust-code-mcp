//! Embedding type definitions shared across crates.
//!
//! Owns the embedding profile data model ([`EmbeddingProfile`] and friends),
//! the runtime/backend descriptor ([`EmbeddingBackend`], [`EmbeddingRuntime`]),
//! the stable identity codec, the profile registry, and the
//! [`EmbeddingError`] type. Runtime embedder implementations live in
//! `rmc-engine` (and downstream crates); this crate stays dependency-light.

pub mod error;
pub use error::EmbeddingError;

pub mod backend;
pub use backend::{EmbeddingBackend, EmbeddingRuntime};

pub mod profile;
pub use profile::{EmbeddingProfile, Qwen3Variant};
pub use profile::{FastembedCpuModel, LocalLoaderSpec, OverlapThresholds, QueryPolicy};

mod identity;

mod util;

pub mod profile_registry;
pub use profile_registry::{ProfileRegistry, ProfileRegistryError};

pub mod remote_spec;
pub use remote_spec::{
    CanonicalEndpoint, CostPolicy, DimensionWirePolicy, EncodingFormat, EnvVarName, RemoteAuth,
    RemoteEndpointSpec, RemoteSpecError,
};

/// An embedding vector. Dimension depends on the active backend
/// (1024 for Qwen3-0.6B by default).
pub type Embedding = Vec<f32>;
