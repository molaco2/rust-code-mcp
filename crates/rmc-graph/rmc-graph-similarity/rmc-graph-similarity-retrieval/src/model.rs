//! Similarity-specific option/error types.
//!
//! Output DTOs (`SimilarityPair`/`SimilarityCluster`/`SemanticOverlapsOutput`,
//! ...) live in `rmc_graph_query::model` — the single DTO home — and are
//! imported by [`crate::semantic`], not duplicated here.

use std::path::PathBuf;

use rmc_graph_model::NodeKind;

/// Intent axis for `semantic_overlaps`, orthogonal to the `output_mode`
/// rendering axis.
///
/// `purpose` chooses *what question is being asked* — "find near-exact
/// duplicates" vs "find families of related code" — and from that derives a
/// tuned threshold, output shape, minimum cluster size, and cohesion-floor.
/// `output_mode` independently chooses *how the answer is rendered* (raw
/// `pairs` edges vs union-find `clusters`). The two are kept separate: a caller
/// may ask for `families` intent but still render `pairs`, or vice versa.
///
/// Explicit knobs (`threshold`, `output_mode`, `max_cluster_size`) always win
/// over the preset a `purpose` would otherwise supply, so a `purpose` only
/// fills in the values a caller left unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    /// Near-exact duplicate detection: a high cosine threshold, pair-shaped
    /// output, and exact / content-hash matches (similarity == 1.0) surfaced
    /// ahead of merely-high-cosine pairs.
    DuplicatePairs,
    /// Related-code families: complete-linkage clusters of minimum size ≥ 3
    /// at the profile's family threshold (or model baseline when uncalibrated),
    /// with a cohesion floor preventing loosely-bound clusters.
    Families,
}

impl Purpose {
    /// `purpose`-derived default rendering. `duplicate_pairs` renders raw edges
    /// (`"pairs"`); `families` renders union-find groups (`"clusters"`). Used
    /// only when the caller left `output_mode` unset.
    pub fn default_output_mode(self) -> &'static str {
        match self {
            Purpose::DuplicatePairs => "pairs",
            Purpose::Families => "clusters",
        }
    }

    /// `purpose`-derived threshold given the model's tuned baseline cutoff.
    ///
    /// `duplicate_pairs` raises the bar to a "definitely duplicate" floor
    /// (≥ 0.95, and never below the model baseline); `families` uses the model
    /// baseline so uncalibrated profiles never sit below their own cohesion
    /// floor. Used only when the caller left `threshold` unset.
    pub fn default_threshold(self, baseline: f32) -> f32 {
        match self {
            Purpose::DuplicatePairs => baseline.max(DUPLICATE_PAIRS_THRESHOLD_FLOOR),
            Purpose::Families => baseline.clamp(0.0, 1.0),
        }
    }

    /// Minimum cluster size this `purpose` keeps. `families` enforces ≥ 3 (a
    /// trio is the smallest "family"); `duplicate_pairs` keeps the historical
    /// ≥ 2 so a single duplicate pair still clusters.
    pub fn min_cluster_size(self) -> usize {
        match self {
            Purpose::DuplicatePairs => MIN_CLUSTER_SIZE_DEFAULT,
            Purpose::Families => MIN_FAMILY_CLUSTER_SIZE,
        }
    }

    /// Cohesion floor for cluster pruning. Clusters whose weakest internal
    /// edge (`min_similarity`) falls below this are dropped.
    ///
    /// `families` keys the floor off the model baseline by default, or off the
    /// caller-supplied `threshold` when explicitly overridden.
    /// `duplicate_pairs` returns `None` (no extra floor beyond its high
    /// threshold).
    pub fn cohesion_floor(self, floor: f32) -> Option<f32> {
        match self {
            Purpose::DuplicatePairs => None,
            Purpose::Families => Some(floor.clamp(0.0, 1.0)),
        }
    }
}

/// "Definitely duplicate" cosine floor for the `duplicate_pairs` purpose.
pub const DUPLICATE_PAIRS_THRESHOLD_FLOOR: f32 = 0.95;
/// Smallest union-find cluster the legacy / `duplicate_pairs` path keeps.
pub const MIN_CLUSTER_SIZE_DEFAULT: usize = 2;
/// Smallest "family" cluster the `families` purpose keeps.
pub const MIN_FAMILY_CLUSTER_SIZE: usize = 3;

#[derive(Debug, Clone, Default)]
pub struct SemanticOverlapOptions {
    pub threshold: Option<f32>,
    pub max_pairs: Option<usize>,
    pub offset: Option<usize>,
    pub summary: Option<bool>,
    pub max_cluster_size: Option<usize>,
    pub output_mode: Option<String>,
    /// Old spelling of `include_tests` (`skip_test_chunks = !include_tests`). Read only when
    /// `include_tests` is absent; a run that reads it reports a diagnostic.
    pub skip_test_chunks: Option<bool>,
    /// Admit test and test-support items as seeds. Default: `false`.
    pub include_tests: Option<bool>,
    /// Admit example and bench items as seeds. Default: `false`.
    pub include_examples: Option<bool>,
    pub cross_crate_only: Option<bool>,
    pub top_k_per_node: Option<usize>,
    pub max_scored_pairs: Option<usize>,
    pub max_emitted_edges: Option<usize>,
    pub include_trivial_kinds: Option<bool>,
    /// Admit the members that a built-in `#[derive(...)]` adds (`<T as Clone>::clone`,
    /// `<T as Debug>::fmt`, ...). Default: `false`, because the derived members of two types
    /// look alike and fill the duplicate and family results.
    pub include_derived: Option<bool>,
    pub item_kind: Option<String>,
    pub crate_name: Option<String>,
    /// Intent axis. `None` preserves the historical behavior exactly (clusters
    /// of min-size 2 at the model baseline threshold, no cohesion floor); when
    /// set, supplies presets for any threshold / output-mode / min-size /
    /// cohesion knobs the caller left unset.
    pub purpose: Option<Purpose>,
}

#[derive(Debug, thiserror::Error)]
pub enum GraphSimilarityError {
    #[error("failed to canonicalize {directory}: {source}")]
    InvalidDirectory {
        directory: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("no snapshot at {directory}")]
    MissingSnapshot { directory: PathBuf },
    #[error("no node found for qualified name `{0}`")]
    UnknownCrateFilter(String),
    #[error("`{name}` is a {kind:?}, expected a Crate or its root Module")]
    InvalidCrateFilterKind { name: String, kind: NodeKind },
    #[error("`{name}` resolves to a Module with no crate_id")]
    ModuleMissingCrateId { name: String },
    #[error(
        "unknown item_kind `{0}`; expected Function | Struct | Enum | Union | Trait | TypeAlias | Const | Static | AssocFunction | AssocConst | AssocType | Method | EnumVariant | MacroDef"
    )]
    InvalidItemKindFilter(String),
    #[error("output_mode must be \"pairs\" or \"clusters\"; got `{0}`")]
    InvalidOutputMode(String),
    #[error("purpose must be \"duplicate_pairs\" or \"families\"; got `{0}`")]
    InvalidPurpose(String),
}

impl Purpose {
    /// Parse the tool-facing `purpose` string (snake_case) into a [`Purpose`].
    /// Mirrors the serde rename so the tool param and the enum stay in lockstep
    /// without pulling `schemars` into this crate.
    pub fn parse(raw: &str) -> Result<Self, GraphSimilarityError> {
        match raw {
            "duplicate_pairs" => Ok(Purpose::DuplicatePairs),
            "families" => Ok(Purpose::Families),
            other => Err(GraphSimilarityError::InvalidPurpose(other.to_string())),
        }
    }
}
