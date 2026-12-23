//! Confined BM25 indexing.

pub use crate::incremental_service::{
    IncrementalIndexOutcome, IncrementalIndexRequest, index_project_incrementally,
};
pub use crate::search::open_bm25_search;
pub use crate::tantivy_adapter::TantivyAdapter;
pub use crate::unified::{
    IndexFileResult, IndexStats, UnifiedIndexer, WorkspaceIndexObservation, WorkspaceIndexState,
    current_workspace_index_state, current_workspace_index_state_with_fingerprint,
    current_workspace_index_state_with_snapshot, observe_workspace_index_inputs,
    read_workspace_index_state,
};
pub use rmc_indexing_sources::project_paths::IndexingProjectPaths;
pub use rmc_indexing_sources::{EditionSource, SuppliedEditions, cargo_metadata_runs};
