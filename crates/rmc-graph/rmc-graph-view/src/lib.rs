//! Navigation/read-view composition over a published graph snapshot.
//!
//! This module is intentionally thin: it resolves stable addresses into graph
//! locations and assembles bounded, deterministic context views from existing
//! `OpenedSnapshot` query helpers.

mod body;
mod cluster_stub;
mod context;
mod copies;
mod cost;
mod location;
mod navigate;
mod reexport_trail;
mod reference_owners;
mod rust_outline;
mod snapshot_freshness;

#[cfg(test)]
mod test_support;

pub use cluster_stub::{ClusterId, ClusterPin};
pub use context::{
    BodySlice, CallSiteRef, CallSlice, ContextView, CratePin, EXPORTS_ORDER_BY, ExportsKind,
    MapPane, ModuleDependencyDetail, ModulePin, NeighborKind, NeighborSlot, NodePin, ReexportSite,
    ReferenceSite, UsageSummaryDetail, ViewOptions, impl_member_module, map_pane_scope_key,
    neighbors_order_by,
};
pub use location::{ContextScale, Location, NavigationTarget, Span, Visibility};
pub use navigate::{
    NavStep, Navigator, SpanTranslator, TrailKind, ViewError, ViewQuerySource, ZOOM_RULE_CRATE,
    ZOOM_RULE_FILE, ZOOM_RULE_IDS, ZOOM_RULE_ITEM, ZOOM_RULE_MODULE, ZOOM_RULE_WORKSPACE,
    ZoomCandidate, ZoomPick, ZoomSalience, trail_order_by, zoom_in_rule, zoom_rule_id,
};
pub use reexport_trail::{ReexportHop, re_export_path};
pub use rust_outline::{
    DEFAULT_OUTLINE_MAX_BYTES, RenderedOutline, RustOutlineOptions, render_rust_file_outline,
    render_rust_outline,
};
pub use snapshot_freshness::{FreshnessError, SnapshotFreshness, snapshot_freshness};
