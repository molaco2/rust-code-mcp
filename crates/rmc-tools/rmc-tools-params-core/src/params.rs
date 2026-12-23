//! Parameter and schema structs for the MCP tool router.
//!
//! Split by endpoint family. Submodules are flat-re-exported so callers can
//! continue to use `rmc_tools::params::FooParams` regardless of family.

pub use crate::navigate_params::*;

#[derive(Debug, Default, Clone, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
pub struct ListPaginationParams {
    #[schemars(
        description = "Max returned items (default 50, or 20/15/12/10 by mode). Defaults: 50 (workspace_overview, lookup, crate_metrics, forbidden_dependencies), 20 (by_content text/semantic/exact_literal, similar_to, by_signature, by_attribute, list_contents, crate_edges), 15 (by_content hybrid, cluster, structural), 12 (name_collisions), 10 (dead_pub_report). Maximum 512 for cluster and similar_to (a larger value is clamped with a request_notice; next_cursor pages the rest)."
    )]
    #[serde(default)]
    pub limit: Option<usize>,
    #[schemars(description = "Zero-based item offset (default 0).")]
    #[serde(default)]
    pub offset: Option<usize>,
    #[schemars(
        description = "Omit bulky per-item fields when true (default false). Every row keeps its name, file, lines and signature: a lookup row drops its doc preview and gives `signature`."
    )]
    #[serde(default)]
    pub summary: Option<bool>,
    #[schemars(
        description = "Continuation cursor: `page.next_cursor` of an earlier page. Send the same request with the cursor in place of offset and limit (the cursor's own offset or limit may stay); it is bound to the snapshot and the request, and refused otherwise (cursor_stale, cursor_conflict)."
    )]
    #[serde(default)]
    pub cursor: Option<String>,
}

/// The closed set of Cargo target kinds a crate node can carry (TM-03/TM-11).
///
/// Request fields use this type instead of free strings so a typo such as
/// `library` is rejected while the request is still being parsed — before any
/// graph state is opened or checked — and so responses can render a target kind
/// that is impossible to spell inconsistently. `Unknown` is a real value: the
/// graph records it for a crate node whose owning Cargo target could not be
/// classified.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CrateTargetKind {
    Lib,
    Bin,
    Example,
    Test,
    Bench,
    Build,
    Unknown,
}

impl CrateTargetKind {
    /// Every accepted value, in the order the allow-list error names them.
    pub const ALL: [Self; 7] = [
        Self::Lib,
        Self::Bin,
        Self::Example,
        Self::Test,
        Self::Bench,
        Self::Build,
        Self::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lib => "lib",
            Self::Bin => "bin",
            Self::Example => "example",
            Self::Test => "test",
            Self::Bench => "bench",
            Self::Build => "build",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a REQUEST value: case/whitespace-insensitive, and an unknown
    /// spelling is an error naming the whole allow-list.
    pub fn parse(value: &str) -> Result<Self, String> {
        let normalized = value.trim().to_ascii_lowercase();
        Self::ALL
            .into_iter()
            .find(|kind| kind.as_str() == normalized)
            .ok_or_else(|| {
                format!(
                    "unknown target kind `{value}`; expected lib, bin, example, test, bench, build, or unknown"
                )
            })
    }

    /// Classify a GRAPH-recorded target kind. Graph data is not a request, so an
    /// absent or unrecognized kind is `Unknown` rather than an error.
    pub fn from_graph_kind(kind: Option<&str>) -> Self {
        kind.and_then(|kind| Self::parse(kind).ok())
            .unwrap_or(Self::Unknown)
    }
}

impl std::fmt::Display for CrateTargetKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for CrateTargetKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
#[path = "../tests/params_tests.rs"]
mod tests;
