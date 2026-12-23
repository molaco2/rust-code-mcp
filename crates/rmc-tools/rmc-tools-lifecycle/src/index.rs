//! MCP tool for manual codebase indexing
//!
//! Provides the `index_codebase` tool which allows manual triggering of
//! fingerprint-gated confined indexing with optional force reindex.

use crate::response::json_result;
use rmc_indexing::indexing::{IncrementalIndexRequest, IndexStats, index_project_incrementally};
use rmc_runtime::defaults::automatic_embedding_backend;
use rmc_runtime::project_paths::ProjectPaths;
use rmcp::{ErrorData as McpError, model::CallToolResult};
use serde::Serialize;
use std::path::PathBuf;
use tracing;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct IndexCodebaseParams {
    #[schemars(description = "Absolute path to codebase directory")]
    pub directory: String,
    #[schemars(description = "Force full reindex even if already indexed (default: false)")]
    pub force_reindex: Option<bool>,
    #[schemars(
        description = "Deprecated compatibility field. `index_codebase` is BM25-only, so this is ignored."
    )]
    pub model: Option<String>,
    #[schemars(
        description = "Deprecated compatibility field. `index_codebase` is BM25-only, so this is ignored."
    )]
    pub embedding_profile: Option<String>,
}

/// The request fields that `index_codebase` ignores, because it is BM25-only.
fn ignored_params(model: Option<&str>, embedding_profile: Option<&str>) -> Vec<&'static str> {
    let mut ignored = Vec::new();
    if embedding_profile.is_some() {
        ignored.push("embedding_profile");
    }
    if model.is_some() {
        ignored.push("model");
    }
    ignored
}

/// The `index_codebase` result, as JSON.
#[derive(Debug, Serialize)]
pub(crate) struct IndexCodebaseResult {
    pub(crate) directory: String,
    /// `indexed` (the run wrote the index), `up_to_date` (the source-state marker matched, so
    /// nothing was written), `no_updates_needed` (nothing was written, and some files were
    /// skipped), or `no_rust_files`.
    pub(crate) outcome: &'static str,
    /// Why the run wrote the index: `force_reindex` or `source_changed`. Only with `indexed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rebuild_reason: Option<&'static str>,
    pub(crate) files: IndexCodebaseFiles,
    pub(crate) chunks: IndexCodebaseChunks,
    pub(crate) indexing_mode: &'static str,
    pub(crate) background_sync: &'static str,
    /// The request fields that the tool ignored (it is BM25-only).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) ignored_params: Vec<&'static str>,
    pub(crate) elapsed_ms: u64,
}

#[derive(Debug, Serialize)]
pub(crate) struct IndexCodebaseFiles {
    pub(crate) rust: usize,
    pub(crate) indexed: usize,
    pub(crate) unchanged: usize,
    pub(crate) skipped_or_removed: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct IndexCodebaseChunks {
    /// The chunks in the index after the run. Absent when the count could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) in_index: Option<usize>,
    /// The chunks that this run wrote (0 when nothing was written).
    pub(crate) written: usize,
}

pub(crate) fn index_codebase_result(
    stats: &IndexStats,
    directory: &str,
    background_sync: &'static str,
    force: bool,
    elapsed: std::time::Duration,
    ignored_params: Vec<&'static str>,
) -> IndexCodebaseResult {
    let (outcome, rebuild_reason) = if stats.total_files == 0 {
        ("no_rust_files", None)
    } else if stats.indexed_files == 0 {
        if stats.skipped_files == 0 {
            ("up_to_date", None)
        } else {
            ("no_updates_needed", None)
        }
    } else if force {
        ("indexed", Some("force_reindex"))
    } else {
        ("indexed", Some("source_changed"))
    };
    IndexCodebaseResult {
        directory: directory.to_string(),
        outcome,
        rebuild_reason,
        files: IndexCodebaseFiles {
            rust: stats.total_files,
            indexed: stats.indexed_files,
            unchanged: stats.unchanged_files,
            skipped_or_removed: stats.skipped_files,
        },
        chunks: IndexCodebaseChunks {
            in_index: stats.chunks_in_index,
            written: stats.total_chunks,
        },
        indexing_mode: "bm25_only",
        background_sync,
        ignored_params,
        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    }
}

fn indexing_error_to_mcp(error: anyhow::Error, dir: &std::path::Path) -> McpError {
    McpError::invalid_params(
        format!("Indexing failed for '{}': {}", dir.display(), error),
        None,
    )
}

/// Index a codebase directory with automatic change detection
///
/// This is the main entry point for the `index_codebase` MCP tool.
/// It reuses an unchanged index or performs one confined full rebuild when the source fingerprint changes.
pub async fn index_codebase(
    params: IndexCodebaseParams,
    runtime: &rmc_runtime::RuntimeState,
    sync_manager: Option<&std::sync::Arc<rmc_runtime::SyncManager>>,
    search_cache: Option<&rmc_runtime::SearchRuntimeCache>,
) -> Result<CallToolResult, McpError> {
    let dir = PathBuf::from(&params.directory);
    let force = params.force_reindex.unwrap_or(false);

    let workspace = runtime.admit_workspace(&dir).map_err(|error| {
        McpError::invalid_params(format!("cannot admit workspace: {error}"), None)
    })?;
    let workspace_lock = runtime
        .workspace_locks()
        .lock_exclusive_root(&workspace, &dir)
        .await;
    let runtime = runtime.clone();
    let sync_manager = sync_manager.cloned();
    let search_cache = search_cache.cloned();
    // Slice 5a: run the entire locked indexing & sync-tracking sequence in a runtime-owned
    // exclusive task polled on blocking workers (no read semaphores), so a dropped client request
    // cannot release the exclusive lock mid-Tantivy write.
    workspace_lock
        .run_exclusive_async(async move {
            if force {
                if let Some(search_cache) = &search_cache {
                    search_cache.invalidate_workspace(&dir);
                }
            }

            tracing::info!("Indexing codebase: {} (force: {})", dir.display(), force);

            let ignored =
                ignored_params(params.model.as_deref(), params.embedding_profile.as_deref());
            if !ignored.is_empty() {
                tracing::warn!(
                    "index_codebase is BM25-only, so it ignored: {}",
                    ignored.join(", ")
                );
            }
            // BM25-only indexing always uses the default backend for path shaping and sync tracking.
            let backend = automatic_embedding_backend();
            let paths = ProjectPaths::from_workspace(&workspace, &backend);

            let tantivy_root =
                runtime
                    .create_tantivy_root(&paths.tantivy_rel)
                    .map_err(|error| {
                        McpError::internal_error(
                            format!("admit Tantivy artifact root: {error:#}"),
                            None,
                        )
                    })?;
            let snapshot = runtime
                .workspace_graph_store(&workspace)
                .ok()
                .and_then(|store| rmc_graph_store::open_current(&store).ok().flatten());

            let edition_source = runtime
                .edition_source_async(&workspace, snapshot.as_ref())
                .await;
            let outcome = index_project_incrementally(IncrementalIndexRequest {
                workspace,
                tantivy_root,
                backend: backend.clone(),
                codebase_loc: None,
                force_reindex: force,
                snapshot,
                edition_source,
            })
            .await
            .map_err(|error| indexing_error_to_mcp(error, &dir))?;
            let stats = &outcome.stats;

            // Track directory for background sync if indexing was successful
            if let Some(sync_mgr) = &sync_manager {
                if stats.indexed_files > 0 || stats.unchanged_files > 0 {
                    sync_mgr
                        .track_directory_for_backend(dir.clone(), &backend)
                        .await;
                    tracing::info!(
                        "Directory considered for background sync: {}",
                        dir.display(),
                    );
                }
            }

            json_result(&index_codebase_result(
                stats,
                &params.directory,
                match sync_manager.is_some() {
                    false => "disabled",
                    true => "enabled (5-minute interval; BM25-only)",
                },
                force,
                outcome.elapsed,
                ignored,
            ))
        })
        .await
        .map_err(|e| McpError::internal_error(format!("index_codebase task failed: {e}"), None))?
}

#[cfg(test)]
#[path = "../tests/index_tests.rs"]
mod tests;
