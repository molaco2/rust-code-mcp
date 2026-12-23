//! (§3.5 / 4e) BM25/Tantivy search-index refresh after a source-changing `act_edit`.
//!
//! The BM25/keyword-search domain is SEPARATE from the hypergraph (which `build_hypergraph` / the
//! 4a/4d refresh path keep fresh). `search` opens the on-disk Tantivy index FRESH on every call —
//! the [`crate::SearchRuntimeCache`] caches only the embedding generator, not the BM25 reader — so
//! search freshness is purely a function of the on-disk index. After an applied edit the index is
//! stale for the touched files, so we run a fingerprint-gated, BM25-only confined rebuild (the
//! same path the background sync uses) so the next keyword search reflects the edit rather than
//! pre-edit hits.
//!
//! LOCK-FREE by contract: `act_edit` already holds the workspace exclusive lock (the single
//! coordinator, §3.5/4d) — the same lock the background sync takes — so this never races a
//! concurrent `build_hypergraph` / sync / live session on the same workspace. It must NOT re-acquire
//! the lock (that would deadlock).

use crate::defaults::automatic_embedding_backend;
use crate::{BuildInputPolicy, SearchRuntimeCache, WorkspaceLockGuard, WorkspaceLockRegistry};
use anyhow::Result;
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_indexing::indexing::{
    IncrementalIndexRequest, index_project_incrementally, observe_workspace_index_inputs,
    open_bm25_search, read_workspace_index_state,
};
use rmc_workspace_fs::{ArtifactFs, ArtifactRel, FileKind, MAX_FILES_OPENED, WorkspaceFs};
use std::path::Path;

/// Refresh the BM25/Tantivy index for `codebase` (BM25-only, source-fingerprint gated). Returns the
/// number of files indexed, or `0` when no index exists yet — an
/// unindexed workspace has nothing to refresh (the user runs `index_codebase` first; subsequent
/// edits keep it fresh), mirroring the background sync's skip.
///
/// The caller MUST already hold the workspace exclusive lock.
pub(crate) async fn reindex_bm25_incremental(
    workspace: WorkspaceFs,
    artifact_root: &ArtifactFs,
    tantivy_rel: &ArtifactRel,
    backend: EmbeddingBackend,
    policy: &BuildInputPolicy,
) -> Result<usize> {
    let Some(identity) = artifact_root.stat_optional(tantivy_rel)? else {
        return Ok(0);
    };
    anyhow::ensure!(
        identity.file_type() == FileKind::Directory,
        "Tantivy artifact is not a directory"
    );
    let tantivy_root = artifact_root.open_subroot(tantivy_rel)?;
    let snapshot = rmc_graph_store::GraphStoreRoot::new(artifact_root.clone())?
        .for_workspace(&workspace)
        .ok()
        .and_then(|store| rmc_graph_store::open_current(&store).ok().flatten());
    let edition_source = policy
        .edition_source_async(&workspace, artifact_root, snapshot.as_ref())
        .await;
    let outcome = index_project_incrementally(IncrementalIndexRequest {
        workspace,
        tantivy_root,
        backend,
        codebase_loc: None,
        force_reindex: false,
        snapshot,
        edition_source,
    })
    .await?;
    Ok(outcome.stats.indexed_files)
}

/// The three-way outcome of the post-edit BM25 refresh (§4e), so the caller's user-facing warning is
/// accurate per case rather than falsely promising "no stale results" when invalidation didn't take.
#[derive(Debug)]
#[doc(hidden)]
pub enum RefreshOutcome {
    /// The confined refresh succeeded; the on-disk index is fresh — the next `search` reflects
    /// the edit. No payload: "fresh" is the whole signal (the file count is the indexer's concern).
    Refreshed,
    /// The reindex faulted but the stale/partial index was REMOVED (or was already absent): the next
    /// `search` finds no index and rebuilds, so no stale results will be served. Carries the error.
    Invalidated(anyhow::Error),
    /// The reindex faulted AND the stale index could NOT be removed (it still exists): it may persist
    /// and could serve pre-edit results until `index_codebase` is rerun. Carries the error.
    InvalidationFailed(anyhow::Error),
}

/// Reindex the BM25 index after an applied edit and, on failure, INVALIDATE the on-disk index so the
/// next `search` reports no index and rebuilds rather than silently serving stale pre-edit hits
/// (§1.6: never serve a stale search index). A rebuild that faults mid-run can also
/// leave the index partially updated / indeterminate, so removal is the honest recovery. Removal is
/// best-effort, so it can itself fail (lock/perms); the [`RefreshOutcome`] distinguishes that case
/// ([`RefreshOutcome::InvalidationFailed`]) from a clean invalidation so the caller never claims "no
/// stale results" when the index may still be readable. The caller MUST already hold the workspace
/// exclusive lock (same contract as [`reindex_bm25_incremental`]).
#[doc(hidden)]
pub async fn refresh_bm25_or_invalidate(
    workspace: WorkspaceFs,
    artifact_root: &ArtifactFs,
    tantivy_rel: &ArtifactRel,
    backend: EmbeddingBackend,
    policy: &BuildInputPolicy,
) -> RefreshOutcome {
    invalidate_index_on_error(
        artifact_root,
        tantivy_rel,
        reindex_bm25_incremental(workspace, artifact_root, tantivy_rel, backend, policy).await,
    )
}

/// IMPURE seam: on a reindex error, best-effort-remove the (now stale / possibly partial) Tantivy
/// index artifact so the next search sees "no index" instead of stale-but-readable content,
/// then classify via the pure [`invalidation_outcome`]. The ONLY impure thing here is the
/// `remove_dir_all`; the `removed` flag it feeds the policy is the ACTUAL post-condition (is the
/// index gone?), so a removal failure surfaces honestly as [`RefreshOutcome::InvalidationFailed`]
/// rather than a false invalidation. Best-effort: this never errors — the edit stays applied.
fn invalidate_index_on_error(
    artifact_root: &ArtifactFs,
    tantivy_rel: &ArtifactRel,
    result: Result<usize>,
) -> RefreshOutcome {
    let removed = if result.is_err() {
        if artifact_root
            .stat_optional(tantivy_rel)
            .ok()
            .flatten()
            .is_some()
        {
            let _ = artifact_root.remove_tree_bounded(tantivy_rel, MAX_FILES_OPENED);
        }
        // Honest post-condition: the stale/partial index is GONE (removed, or already absent). A
        // removal fault — or a partial removal that leaves the dir — yields `false`.
        artifact_root
            .stat_optional(tantivy_rel)
            .ok()
            .flatten()
            .is_none()
    } else {
        false
    };
    invalidation_outcome(result, removed)
}

/// PURE three-way policy over `(reindex result, was the stale index removed?)` — the testable core,
/// with no indexer or real fs-removal failure to simulate:
/// - reindex `Ok(n)` → [`RefreshOutcome::Refreshed`] (the index is fresh; `removed` is irrelevant);
/// - reindex `Err` AND `removed` → [`RefreshOutcome::Invalidated`] ("no stale results" is accurate);
/// - reindex `Err` AND NOT `removed` → [`RefreshOutcome::InvalidationFailed`] (stale index may persist).
fn invalidation_outcome(reindex: Result<usize>, removed: bool) -> RefreshOutcome {
    match reindex {
        Ok(_) => RefreshOutcome::Refreshed,
        Err(error) if removed => RefreshOutcome::Invalidated(error),
        Err(error) => RefreshOutcome::InvalidationFailed(error),
    }
}

/// Outcome of [`ensure_bm25_fresh`], always handing back a held **Shared** workspace guard so
/// callers read the on-disk BM25 index without a lock gap.
pub enum EnsureBm25Outcome {
    /// On-disk BM25 index is fresh (either already up to date or just auto-indexed).
    Fresh {
        guard: WorkspaceLockGuard,
        auto_indexed: bool,
        /// True when the original shared guard was dropped and a new lock acquisition occurred.
        lock_reacquired: bool,
    },
    /// On-demand indexing previously failed or stayed incomplete for this exact source
    /// fingerprint; skipped rebuild to prevent infinite retry loops until sources change.
    SkippedAfterFailure {
        guard: WorkspaceLockGuard,
        fingerprint: String,
        /// True when the original shared guard was dropped and a new lock acquisition occurred.
        lock_reacquired: bool,
    },
    /// On-demand indexing ran under the exclusive lock but errored or left the source-state
    /// marker unpublished (for example because a workspace source file failed to parse or is
    /// invalid UTF-8). The failing source fingerprint has been recorded in the loop guard.
    IncompleteOrFailed {
        guard: WorkspaceLockGuard,
        fingerprint: Option<String>,
        error: Option<String>,
    },
}

impl std::fmt::Debug for EnsureBm25Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fresh {
                auto_indexed,
                lock_reacquired,
                ..
            } => f
                .debug_struct("EnsureBm25Outcome::Fresh")
                .field("auto_indexed", auto_indexed)
                .field("lock_reacquired", lock_reacquired)
                .finish_non_exhaustive(),
            Self::SkippedAfterFailure {
                fingerprint,
                lock_reacquired,
                ..
            } => f
                .debug_struct("EnsureBm25Outcome::SkippedAfterFailure")
                .field("fingerprint", fingerprint)
                .field("lock_reacquired", lock_reacquired)
                .finish_non_exhaustive(),
            Self::IncompleteOrFailed {
                fingerprint, error, ..
            } => f
                .debug_struct("EnsureBm25Outcome::IncompleteOrFailed")
                .field("fingerprint", fingerprint)
                .field("error", error)
                .finish_non_exhaustive(),
        }
    }
}

impl EnsureBm25Outcome {
    pub fn into_guard(self) -> WorkspaceLockGuard {
        match self {
            Self::Fresh { guard, .. }
            | Self::SkippedAfterFailure { guard, .. }
            | Self::IncompleteOrFailed { guard, .. } => guard,
        }
    }

    /// True whenever `ensure_bm25_fresh` dropped the caller's original shared guard and acquired a
    /// new lock, so any pre-BM25 snapshot probe from the prior acquisition must be discarded.
    pub fn lock_reacquired(&self) -> bool {
        match self {
            Self::Fresh {
                lock_reacquired, ..
            }
            | Self::SkippedAfterFailure {
                lock_reacquired, ..
            } => *lock_reacquired,
            Self::IncompleteOrFailed { .. } => true,
        }
    }
}

struct Bm25Probe {
    fresh: bool,
    fingerprint: Option<String>,
    /// True when observing workspace Rust source inputs itself failed (for example an invalid
    /// UTF-8 `.rs` file), distinguishing deterministic source defects from transient storage I/O
    /// errors.
    source_observation_failed: bool,
}

/// Deterministic 128-bit FNV-1a raw-bytes fallback fingerprint used when
/// `observe_workspace_index_inputs` errors (for example on an invalid UTF-8 `.rs` file), so the
/// loop guard still keys on the exact bytes on disk and resumes as soon as any file changes.
fn fallback_raw_rs_fingerprint(workspace: &WorkspaceFs) -> Option<String> {
    const FNV_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const FNV_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = FNV_OFFSET;
    let mut feed = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u128::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };
    let mut saw_any = false;
    let observed = rmc_graph_store::observe_workspace_sources(
        workspace,
        None,
        |path, _| path.extension().is_some_and(|ext| ext == "rs"),
        |path, bytes| {
            saw_any = true;
            feed(path.as_os_str().as_encoded_bytes());
            feed(&[0]);
            feed(&(bytes.len() as u64).to_le_bytes());
            feed(bytes);
            feed(&[0xff]);
            Ok(())
        },
    );
    let _ = observed;
    saw_any.then(|| format!("raw-fallback:{hash:032x}"))
}

fn probe_bm25_freshness(
    workspace: &WorkspaceFs,
    artifact_root: &ArtifactFs,
    tantivy_rel: &ArtifactRel,
    policy: &BuildInputPolicy,
) -> Bm25Probe {
    let snapshot = rmc_graph_store::GraphStoreRoot::new(artifact_root.clone())
        .ok()
        .and_then(|root| root.for_workspace(workspace).ok())
        .and_then(|store| rmc_graph_store::open_current(&store).ok().flatten());
    let editions = policy.edition_source(workspace, artifact_root, snapshot.as_ref());
    let (_, current_state) =
        observe_workspace_index_inputs(workspace, snapshot.as_ref(), &editions).into_parts();
    match current_state {
        Ok(current) => {
            let fresh = artifact_root
                .open_subroot(tantivy_rel)
                .ok()
                .filter(|tantivy_root| open_bm25_search(tantivy_root.clone()).is_ok())
                .and_then(|tantivy_root| read_workspace_index_state(&tantivy_root).ok().flatten())
                .is_some_and(|stored| stored == current);
            Bm25Probe {
                fresh,
                fingerprint: Some(current.fingerprint),
                source_observation_failed: false,
            }
        }
        Err(_) => Bm25Probe {
            fresh: false,
            fingerprint: fallback_raw_rs_fingerprint(workspace),
            source_observation_failed: true,
        },
    }
}

/// Ensure the workspace's BM25/Tantivy index is fresh using a `Shared -> drop -> Exclusive ->
/// re-check -> index_project_incrementally -> downgrade` protocol with a broken-file fingerprint
/// loop guard.
///
/// Runs strictly process-free under `BuildInputPolicy::UnitInputs` (never invokes `cargo metadata`).
/// If indexing fails or leaves the source-state marker unpublished (e.g. a broken or non-UTF-8
/// source file), the current source fingerprint is recorded in `search_cache` so subsequent
/// searches skip redundant rebuilds until any source file changes or the cache is reset.
pub async fn ensure_bm25_fresh(
    shared_guard: WorkspaceLockGuard,
    workspace_locks: &WorkspaceLockRegistry,
    artifact_root: &ArtifactFs,
    tantivy_rel: &ArtifactRel,
    policy: &BuildInputPolicy,
    search_cache: &SearchRuntimeCache,
) -> Result<EnsureBm25Outcome> {
    let workspace = shared_guard.workspace_root().clone();
    let dir_path = shared_guard.workspace().to_path_buf();
    let identity = workspace.identity();

    // 1. Fast path under Shared guard on a blocking worker.
    let (probe_ws, probe_art, probe_rel, probe_policy) = (
        workspace.clone(),
        artifact_root.clone(),
        tantivy_rel.clone(),
        policy.clone(),
    );
    let (shared_guard, probe) = shared_guard
        .run_blocking(move |_| {
            probe_bm25_freshness(&probe_ws, &probe_art, &probe_rel, &probe_policy)
        })
        .await
        .map_err(|error| anyhow::anyhow!("BM25 readiness probe task failed: {error}"))?;
    if probe.fresh {
        search_cache.clear_failed_bm25_fingerprint(identity);
        return Ok(EnsureBm25Outcome::Fresh {
            guard: shared_guard,
            auto_indexed: false,
            lock_reacquired: false,
        });
    }
    if let Some(ref fingerprint) = probe.fingerprint
        && search_cache.is_failed_bm25_fingerprint(identity, fingerprint)
    {
        return Ok(EnsureBm25Outcome::SkippedAfterFailure {
            guard: shared_guard,
            fingerprint: fingerprint.clone(),
            lock_reacquired: false,
        });
    }

    // 2. Drop Shared, acquire Exclusive, re-check, and run confined incremental rebuild inside
    //    `run_owned` (cancellation-safe, no read-admission semaphores) before downgrading.
    drop(shared_guard);
    let exclusive = workspace_locks
        .lock_exclusive_root(&workspace, Path::new(&dir_path))
        .await;
    let artifact_root = artifact_root.clone();
    let tantivy_rel = tantivy_rel.clone();
    let policy = policy.clone();
    let search_cache = search_cache.clone();

    exclusive
        .run_owned(move |exclusive| async move {
            let (probe_ws, probe_art, probe_rel, probe_policy) = (
                workspace.clone(),
                artifact_root.clone(),
                tantivy_rel.clone(),
                policy.clone(),
            );
            let probe = tokio::task::spawn_blocking(move || {
                probe_bm25_freshness(&probe_ws, &probe_art, &probe_rel, &probe_policy)
            })
            .await
            .map_err(|error| anyhow::anyhow!("BM25 exclusive re-check failed: {error}"))?;
            if probe.fresh {
                search_cache.clear_failed_bm25_fingerprint(identity);
                return Ok(EnsureBm25Outcome::Fresh {
                    guard: exclusive.downgrade(),
                    auto_indexed: false,
                    lock_reacquired: true,
                });
            }
            if let Some(ref fingerprint) = probe.fingerprint
                && search_cache.is_failed_bm25_fingerprint(identity, fingerprint)
            {
                return Ok(EnsureBm25Outcome::SkippedAfterFailure {
                    guard: exclusive.downgrade(),
                    fingerprint: fingerprint.clone(),
                    lock_reacquired: true,
                });
            }

            let backend = automatic_embedding_backend();
            let index_ws = workspace.clone();
            let index_art = artifact_root.clone();
            let index_rel = tantivy_rel.clone();
            let index_policy = policy.clone();
            let index_outcome = exclusive
                .run_exclusive_blocking(async move {
                    let tantivy_root = index_art.create_subroot(&index_rel)?.handle();
                    let snapshot = rmc_graph_store::GraphStoreRoot::new(index_art.clone())
                        .ok()
                        .and_then(|root| root.for_workspace(&index_ws).ok())
                        .and_then(|store| rmc_graph_store::open_current(&store).ok().flatten());
                    let edition_source = index_policy
                        .edition_source_async(&index_ws, &index_art, snapshot.as_ref())
                        .await;
                    index_project_incrementally(IncrementalIndexRequest {
                        workspace: index_ws,
                        tantivy_root,
                        backend,
                        codebase_loc: None,
                        force_reindex: false,
                        snapshot,
                        edition_source,
                    })
                    .await
                })
                .await
                .map_err(|error| anyhow::anyhow!("BM25 auto-index task failed: {error}"))?;

            match index_outcome {
                Ok(_) => {
                    // Verify the source-state marker was actually published and matches disk:
                    // a hard parse failure leaves the marker absent so we must record the loop
                    // guard instead of rebuilding on every subsequent search.
                    let (verify_ws, verify_art, verify_rel, verify_policy) = (
                        workspace.clone(),
                        artifact_root.clone(),
                        tantivy_rel.clone(),
                        policy.clone(),
                    );
                    let post = tokio::task::spawn_blocking(move || {
                        probe_bm25_freshness(&verify_ws, &verify_art, &verify_rel, &verify_policy)
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("BM25 post-index probe failed: {error}"))?;
                    if post.fresh {
                        search_cache.clear_failed_bm25_fingerprint(identity);
                        Ok(EnsureBm25Outcome::Fresh {
                            guard: exclusive.downgrade(),
                            auto_indexed: true,
                            lock_reacquired: true,
                        })
                    } else {
                        // Record the loop guard only when the workspace sources themselves stayed
                        // unchanged (deterministic parse/read hard failure); a concurrent source
                        // edit (`post.fingerprint != probe.fingerprint`) must not poison the new
                        // fingerprint.
                        let unchanged_sources =
                            post.source_observation_failed || post.fingerprint == probe.fingerprint;
                        let failed_fp = post.fingerprint.or(probe.fingerprint);
                        if unchanged_sources && let Some(ref fp) = failed_fp {
                            search_cache.record_failed_bm25_fingerprint(identity, fp.clone());
                        }
                        Ok(EnsureBm25Outcome::IncompleteOrFailed {
                            guard: exclusive.downgrade(),
                            fingerprint: unchanged_sources.then_some(failed_fp).flatten(),
                            error: Some(
                                "BM25 indexing left the source-state marker unpublished (one or more files failed to parse or read)"
                                    .to_string(),
                            ),
                        })
                    }
                }
                Err(error) => {
                    // Only cache the failure fingerprint when workspace source observation itself
                    // fails (e.g. invalid UTF-8 / unreadable `.rs` source). Storage/Tantivy/I/O
                    // errors or transient concurrent edits must NOT poison the source fingerprint,
                    // so subsequent searches recover automatically once storage is repaired.
                    let (verify_ws, verify_art, verify_rel, verify_policy) = (
                        workspace.clone(),
                        artifact_root.clone(),
                        tantivy_rel.clone(),
                        policy.clone(),
                    );
                    let post = tokio::task::spawn_blocking(move || {
                        probe_bm25_freshness(&verify_ws, &verify_art, &verify_rel, &verify_policy)
                    })
                    .await
                    .map_err(|join_err| {
                        anyhow::anyhow!("BM25 post-error probe failed: {join_err}")
                    })?;
                    let cached_fp = if post.source_observation_failed {
                        let fp = post.fingerprint.or(probe.fingerprint);
                        if let Some(ref fp) = fp {
                            search_cache.record_failed_bm25_fingerprint(identity, fp.clone());
                        }
                        fp
                    } else {
                        None
                    };
                    Ok(EnsureBm25Outcome::IncompleteOrFailed {
                        guard: exclusive.downgrade(),
                        fingerprint: cached_fp,
                        error: Some(format!("{error:#}")),
                    })
                }
            }
        })
        .await
        .map_err(|error| anyhow::anyhow!("BM25 ensure_bm25_fresh join error: {error}"))?
}

#[cfg(test)]
#[path = "../tests/search_refresh_tests.rs"]
mod tests;
