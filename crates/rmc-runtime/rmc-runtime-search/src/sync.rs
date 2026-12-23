//! Background sync manager for automatic fingerprint-gated reindexing
//!
//! Matches claude-context's SyncManager behavior:
//! - Runs continuously in background
//! - Syncs every 5 minutes (configurable)
//! - Uses a confined source fingerprint to reuse unchanged indexes
//! - Tracks multiple directories independently

use anyhow::Result;
use rmc_indexing::indexing::{IncrementalIndexRequest, index_project_incrementally};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::{RwLock, watch};
use tracing;

use rmc_engine_embeddings::EmbeddingBackend;
use rmc_workspace_fs::{ArtifactFs, FileKind, RootIdentity, WorkspaceFs, WorkspaceRoot};

use crate::defaults::automatic_embedding_backend;
use crate::workspace_locks::WorkspaceLockRegistry;

#[derive(Clone)]
struct TrackedWorkspace {
    label: PathBuf,
    workspace: WorkspaceFs,
}

/// Snapshot of workspace directories currently tracked by [`SyncManager`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyncManagerStatus {
    pub tracked_count: usize,
    pub tracked_directories: Vec<String>,
}

/// Manages background synchronization of indexed codebases
pub struct SyncManager {
    /// List of directories being tracked
    tracked_dirs: Arc<RwLock<HashMap<RootIdentity, TrackedWorkspace>>>,
    /// Sync interval (default: 5 minutes)
    interval: Duration,
    /// Per-workspace operation locks shared with tool endpoints
    workspace_locks: WorkspaceLockRegistry,
    artifact_root: OnceLock<ArtifactFs>,
    /// The host build-input policy of the runtime this manager is bound to; it decides the syntax edition source.
    input_policy: OnceLock<Arc<crate::BuildInputPolicy>>,
    #[cfg(any(test, feature = "test-support"))]
    untrack_started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl SyncManager {
    /// Create a new sync manager
    ///
    /// # Arguments
    /// * `interval_secs` - Sync interval in seconds (default: 300 = 5 minutes)
    pub fn new(interval_secs: u64) -> Self {
        Self {
            tracked_dirs: Arc::new(RwLock::new(HashMap::new())),
            interval: Duration::from_secs(interval_secs),
            workspace_locks: WorkspaceLockRegistry::new(),
            artifact_root: OnceLock::new(),
            input_policy: OnceLock::new(),
            #[cfg(any(test, feature = "test-support"))]
            untrack_started: Default::default(),
        }
    }

    /// Create a new sync manager with default paths
    ///
    /// Uses XDG-compliant directories or falls back to current directory
    pub fn with_defaults(interval_secs: u64) -> Self {
        Self {
            tracked_dirs: Arc::new(RwLock::new(HashMap::new())),
            interval: Duration::from_secs(interval_secs),
            workspace_locks: WorkspaceLockRegistry::new(),
            artifact_root: OnceLock::new(),
            input_policy: OnceLock::new(),
            #[cfg(any(test, feature = "test-support"))]
            untrack_started: Default::default(),
        }
    }

    #[doc(hidden)]
    pub fn bind_artifact_root(&self, root: ArtifactFs) -> Result<()> {
        if let Some(existing) = self.artifact_root.get() {
            anyhow::ensure!(
                existing.identity() == root.identity(),
                "sync manager artifact root changed"
            );
            return Ok(());
        }
        self.artifact_root
            .set(root)
            .map_err(|_| anyhow::anyhow!("sync manager artifact root initialization raced"))
    }

    #[doc(hidden)]
    pub fn bind_input_policy(&self, policy: Arc<crate::BuildInputPolicy>) -> Result<()> {
        if let Some(existing) = self.input_policy.get() {
            anyhow::ensure!(
                Arc::ptr_eq(existing, &policy) || format!("{existing:?}") == format!("{policy:?}"),
                "sync manager build input policy changed"
            );
            return Ok(());
        }
        self.input_policy
            .set(policy)
            .map_err(|_| anyhow::anyhow!("sync manager build input policy initialization raced"))
    }

    fn artifact_root(&self) -> Result<ArtifactFs> {
        self.artifact_root
            .get()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("sync manager is not bound to an artifact root"))
    }

    /// Get the workspace lock registry shared with this sync manager.
    pub fn workspace_locks(&self) -> WorkspaceLockRegistry {
        self.workspace_locks.clone()
    }

    /// Add a directory to track
    ///
    /// The directory will be automatically synced on the next sync cycle
    pub async fn track_directory(&self, dir: PathBuf) {
        let _ = self.track_directory_checked(dir).await;
    }

    async fn track_directory_checked(&self, dir: PathBuf) -> bool {
        let label = std::path::absolute(&dir).unwrap_or_else(|_| dir.clone());
        let Ok(root) = WorkspaceRoot::open(&dir) else {
            tracing::warn!(directory = %dir.display(), "cannot track an inadmissible workspace");
            return false;
        };
        let workspace = root.handle();
        let identity = workspace.identity();
        let mut dirs = self.tracked_dirs.write().await;
        if dirs
            .insert(
                identity,
                TrackedWorkspace {
                    label: label.clone(),
                    workspace,
                },
            )
            .is_none()
        {
            tracing::info!("Now tracking directory for sync: {}", label.display());
        }
        true
    }

    /// Compatibility wrapper for callers that still pass an embedding backend.
    /// Background sync is BM25-only, so the backend no longer affects tracking.
    pub async fn track_directory_for_backend(
        &self,
        dir: PathBuf,
        _backend: &EmbeddingBackend,
    ) -> bool {
        self.track_directory_checked(dir).await
    }

    /// Remove a directory from tracking
    pub async fn untrack_directory(&self, dir: &Path) -> bool {
        let Ok(root) = WorkspaceRoot::open(dir) else {
            return false;
        };
        self.untrack_workspace_root(&root.handle()).await
    }

    /// Remove only the captured workspace identity; its label is not admitted again.
    pub async fn untrack_workspace_root(&self, workspace: &WorkspaceFs) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        self.signal_untracking_for_test();
        let mut dirs = self.tracked_dirs.write().await;
        if let Some(tracked) = dirs.remove(&workspace.identity()) {
            tracing::info!("Stopped tracking directory: {}", tracked.label.display());
            true
        } else {
            false
        }
    }

    /// Remove all directories from tracking
    pub async fn untrack_all_directories(&self) -> usize {
        #[cfg(any(test, feature = "test-support"))]
        self.signal_untracking_for_test();
        let mut dirs = self.tracked_dirs.write().await;
        let count = dirs.len();
        dirs.clear();
        if count > 0 {
            tracing::info!("Stopped tracking all directories: {}", count);
        }
        count
    }

    /// Get list of tracked directories
    pub async fn get_tracked_directories(&self) -> Vec<PathBuf> {
        let dirs = self.tracked_dirs.read().await;
        let mut dirs = dirs
            .values()
            .map(|tracked| tracked.label.clone())
            .collect::<Vec<_>>();
        dirs.sort();
        dirs
    }

    pub async fn tracked_count(&self) -> usize {
        self.tracked_dirs.read().await.len()
    }

    pub async fn status(&self) -> SyncManagerStatus {
        let tracked_directories = self
            .get_tracked_directories()
            .await
            .into_iter()
            .map(|dir| dir.display().to_string())
            .collect::<Vec<_>>();
        SyncManagerStatus {
            tracked_count: tracked_directories.len(),
            tracked_directories,
        }
    }

    /// Run background sync loop
    ///
    /// This runs forever, checking for changes every `interval` duration.
    /// Designed to be spawned as a background task.
    ///
    /// # Example
    /// ```rust,ignore
    /// use rmc_server::mcp::SyncManager;
    /// use std::sync::Arc;
    /// let sync_manager = Arc::new(SyncManager::with_defaults(300));
    /// tokio::spawn(async move {
    ///     sync_manager.run().await;
    /// });
    /// ```
    pub async fn run(self: Arc<Self>) {
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        self.run_until_shutdown(shutdown_rx).await;
    }

    /// Run background sync loop until shutdown is requested.
    ///
    /// Cancellation is checked before the initial delayed sync and between
    /// periodic sync cycles. An in-flight workspace sync is allowed to finish.
    pub async fn run_until_shutdown(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        tracing::info!(
            "Starting background sync with {}s interval; refreshing BM25 indexes",
            self.interval.as_secs(),
        );

        if *shutdown.borrow() {
            tracing::info!("Background sync shutdown requested before start");
            return;
        }

        // Initial sync after 5 seconds (give system time to start)
        let initial_delay = tokio::time::sleep(Duration::from_secs(5));
        tokio::pin!(initial_delay);
        tokio::select! {
            _ = &mut initial_delay => self.handle_sync_all().await,
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    tracing::info!("Background sync shutdown requested");
                    return;
                }
            }
        }

        // Periodic sync
        let mut interval = tokio::time::interval(self.interval);
        loop {
            tokio::select! {
                _ = interval.tick() => self.handle_sync_all().await,
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        tracing::info!("Background sync shutdown requested");
                        break;
                    }
                }
            }
        }
    }

    /// Sync all tracked directories
    async fn handle_sync_all(&self) {
        let dirs = self
            .tracked_dirs
            .read()
            .await
            .values()
            .cloned()
            .collect::<Vec<_>>();

        if dirs.is_empty() {
            tracing::debug!("No directories to sync");
            return;
        }

        tracing::info!("Syncing {} tracked directories", dirs.len());

        for (i, dir) in dirs.iter().enumerate() {
            tracing::debug!(
                "[{}/{}] Syncing: {}",
                i + 1,
                dirs.len(),
                dir.label.display()
            );

            if let Err(e) = self.sync_directory(dir).await {
                tracing::error!("Failed to sync {}: {}", dir.label.display(), e);
            }
        }

        tracing::info!("Sync cycle complete");
    }

    /// Sync a single directory.
    ///
    /// Reuses a matching BM25 source fingerprint or performs one confined full rebuild.
    async fn sync_directory(&self, tracked: &TrackedWorkspace) -> Result<()> {
        tracked.workspace.revalidate_admitted_label()?;
        let artifact_root = self.artifact_root()?;
        let policy = self
            .input_policy
            .get()
            .ok_or_else(|| anyhow::anyhow!("sync manager is not bound to a build input policy"))?
            .clone();
        let workspace_lock = self
            .workspace_locks
            .lock_exclusive_root(&tracked.workspace, tracked.label.as_path())
            .await;
        let tracked = tracked.clone();
        // Slice 5a: run the confined BM25 rebuild inside a runtime-owned exclusive task polled on
        // blocking workers (no read semaphores), so a shutdown abort cannot drop the exclusive
        // lock mid-Tantivy write.
        workspace_lock
            .run_exclusive_async(async move {
                let dir = tracked.label.as_path();
                let backend = automatic_embedding_backend();
                let paths = crate::project_paths::ProjectPaths::from_workspace(
                    &tracked.workspace,
                    &backend,
                );

                let Some(identity) = artifact_root.stat_optional(&paths.tantivy_rel)? else {
                    tracing::debug!(
                        "No existing BM25 index found for {}; sync skipped",
                        dir.display()
                    );
                    return Ok(());
                };
                anyhow::ensure!(
                    identity.file_type() == FileKind::Directory,
                    "Tantivy artifact is not a directory"
                );
                let tantivy_root = artifact_root.open_subroot(&paths.tantivy_rel)?;
                let snapshot = rmc_graph_store::GraphStoreRoot::new(artifact_root.clone())?
                    .for_workspace(&tracked.workspace)
                    .ok()
                    .and_then(|store| rmc_graph_store::open_current(&store).ok().flatten());

                let edition_source = policy
                    .edition_source_async(&tracked.workspace, &artifact_root, snapshot.as_ref())
                    .await;
                let outcome = index_project_incrementally(IncrementalIndexRequest {
                    workspace: tracked.workspace.clone(),
                    tantivy_root,
                    backend,
                    codebase_loc: None,
                    force_reindex: false,
                    snapshot,
                    edition_source,
                })
                .await?;
                let stats = outcome.stats;

                if stats.indexed_files > 0 {
                    tracing::info!(
                        "✓ Synced {}: {} files indexed, {} chunks",
                        dir.display(),
                        stats.indexed_files,
                        stats.total_chunks
                    );
                } else {
                    tracing::debug!("No changes detected for {}", dir.display());
                }

                Ok(())
            })
            .await
            .map_err(|e| anyhow::anyhow!("background sync task failed: {e}"))?
    }

    /// Trigger an immediate sync for all tracked directories
    ///
    /// Useful for manual sync requests or testing
    pub async fn sync_now(&self) {
        tracing::info!("Manual sync triggered");
        self.handle_sync_all().await;
    }

    /// Trigger an immediate sync for a specific directory
    pub async fn sync_directory_now(&self, dir: &Path) -> Result<()> {
        tracing::info!("Manual sync triggered for: {}", dir.display());
        let workspace = WorkspaceRoot::open(dir)?.handle();
        self.sync_directory(&TrackedWorkspace {
            label: std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()),
            workspace,
        })
        .await
    }
}

impl SyncManager {
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub async fn hold_untracking_for_test(
        &self,
    ) -> (impl Send, tokio::sync::oneshot::Receiver<()>) {
        let held = Arc::clone(&self.tracked_dirs).write_owned().await;
        let (started, observed) = tokio::sync::oneshot::channel();
        *self
            .untrack_started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(started);
        (held, observed)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn signal_untracking_for_test(&self) {
        if let Some(started) = self
            .untrack_started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = started.send(());
        }
    }
}

#[cfg(test)]
#[path = "../tests/sync_tests.rs"]
mod tests;
