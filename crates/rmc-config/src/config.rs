//! Configuration management with environment variable support
//!
//! Provides a centralized configuration system for the MCP server

pub use crate::enforcement::{
    AllowlistHit, BodyPreflightConfig, BoundaryAllowlist, BoundaryAllowlistEntry, BoundaryMatch,
    EnforcementConfig, QualityLimits, QualityThresholds,
};
pub use crate::errors::{Error, Result};
pub use crate::indexer::TantivyConfig;
pub use crate::indexer::{IndexerConfig, IndexerCoreConfig};
