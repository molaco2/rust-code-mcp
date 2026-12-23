//! Options and error types for the pure snapshot audits.
//!
//! Moved here from `rmc-graph`'s `graph/query/audits.rs`. The shared
//! [`GraphAuditError`] is shared by the snapshot and syntax audit runners.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use rmc_graph_model::{ItemKind, NodeId, NodeKind};
use rmc_graph_query::model::AuditUncertainty;

/// The proved findings of a snapshot audit, and the uncertainties of the compilations that it
/// read. The granular audits refuse when `uncertainties` is not empty; the `structural` roles of
/// discover give this output instead.
///
/// A finding is proved when no uncertainty can change it. A finding that an uncertain region
/// covers is not in `findings`, and `unproved_findings` counts it. While `uncertainties` is not
/// empty, a miss is not a proof of absence: an uncertain region can hide an item.
#[derive(Debug, Clone)]
pub struct ProvedAuditOutput<T> {
    pub findings: Vec<T>,
    pub unproved_findings: usize,
    pub uncertainties: Vec<AuditUncertainty>,
}

#[derive(Debug, Clone, Default)]
pub struct MutStaticAuditOptions {
    pub crate_name: Option<String>,
    /// Leave out the statics in test and test-support code (by the role of each item).
    pub skip_test_items: bool,
    /// The compilations to read (crate nodes), for example the compilations that the role
    /// filter of a request admits. `None` reads every compilation that `crate_name` selects (every
    /// compilation without a crate name).
    pub compilations: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, Clone, Default)]
pub struct RecursionCheckOptions {
    pub crate_name: Option<String>,
    pub max_cycle_length: Option<usize>,
    /// The compilations to read (crate nodes), for example the compilations that the role
    /// filter of a request admits. `None` reads every compilation that `crate_name` selects (every
    /// compilation without a crate name).
    pub compilations: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, Clone)]
pub struct MissingDocsAuditOptions {
    pub crate_name: Option<String>,
    pub kind_filter: Option<HashSet<ItemKind>>,
    pub skip_test_items: bool,
    /// The compilations to read (crate nodes), as in [`MutStaticAuditOptions`].
    pub compilations: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, Clone)]
pub struct DeriveAuditOptions {
    pub crate_name: Option<String>,
    pub kind_filter: Option<HashSet<ItemKind>>,
    pub required_derives: HashSet<String>,
    pub pub_only: bool,
    pub skip_test_items: bool,
    /// The compilations to read (crate nodes), as in [`MutStaticAuditOptions`].
    pub compilations: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, Clone)]
pub struct ChannelCapacityAuditOptions {
    pub crate_name: Option<String>,
    pub skip_test_fns: bool,
    /// The compilations to read (crate nodes), for example the compilations that the role
    /// filter of a request admits. `None` reads every compilation that `crate_name` selects (every
    /// compilation without a crate name).
    pub compilations: Option<BTreeSet<NodeId>>,
}

/// Output-9 step 5: the unsafe audit over the compilations of a role filter, as the other source
/// scans. `skip_test_fns` leaves out the `unsafe` syntax in `#[cfg(test)]` code of the read files.
#[derive(Debug, Clone, Default)]
pub struct UnsafeAuditOptions {
    pub crate_name: Option<String>,
    pub skip_test_fns: bool,
    /// The compilations to read (crate nodes). `None` reads every compilation that `crate_name`
    /// selects (every compilation without a crate name).
    pub compilations: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, Clone)]
pub struct FnBodyAuditOptions {
    pub crate_name: Option<String>,
    pub patterns: Option<Vec<String>>,
    pub skip_test_fns: bool,
    /// The compilations to read (crate nodes), for example the compilations that the role
    /// filter of a request admits. `None` reads every compilation that `crate_name` selects (every
    /// compilation without a crate name).
    pub compilations: Option<BTreeSet<NodeId>>,
}

#[derive(Debug, thiserror::Error)]
pub enum GraphAuditError {
    #[error("no snapshot at {directory}")]
    MissingSnapshot { directory: PathBuf },
    #[error("no node found for qualified name `{0}`")]
    UnknownCrateFilter(String),
    #[error("`{name}` is a {kind:?}, expected a Crate or its root Module")]
    InvalidCrateFilterKind { name: String, kind: NodeKind },
    #[error("{0}")]
    InvalidPattern(String),
    #[error(
        "{audit} cannot return complete results because {uncertainty_count} relevant graph uncertainties remain: {reasons}"
    )]
    IncompleteCoverage {
        audit: &'static str,
        uncertainty_count: usize,
        reasons: String,
    },
}
