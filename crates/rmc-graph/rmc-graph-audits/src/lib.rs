//! Snapshot and edition-aware syntax audits (zero rust-analyzer).
//!
//! Audits that read only the persisted snapshot
//! ([`rmc_graph_store::OpenedSnapshot`]): missing-docs, derive,
//! recursion-check, mut-static, unsafe-block, channel-capacity, and fn-body. Audit
//! finding DTOs live in [`rmc_graph_query::model`] — the single home for
//! query/audit result types.

pub mod channel;
pub mod derive;
pub mod docs;
pub mod fn_body;
pub mod model;
pub mod recursion;
pub mod runners;
pub mod statics;
mod syntax;
pub mod unsafe_blocks;

pub use model::{
    ChannelCapacityAuditOptions, DeriveAuditOptions, FnBodyAuditOptions, GraphAuditError,
    MissingDocsAuditOptions, MutStaticAuditOptions, ProvedAuditOutput, RecursionCheckOptions,
    UnsafeAuditOptions,
};
pub use runners::{
    resolve_crate_filter, run_channel_capacity_audit, run_derive_audit, run_derive_audit_proved,
    run_fn_body_audit, run_missing_docs_audit, run_missing_docs_audit_proved, run_mut_static_audit,
    run_mut_static_audit_proved, run_recursion_check, run_unsafe_audit, run_unsafe_audit_filtered,
    run_unsafe_audit_with,
};
pub use statics::SnapshotAuditsExt;
