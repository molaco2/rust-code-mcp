//! Background graph builds and the facts of a stale answer (on-point slice 2, proposal section 8).
//!
//! A source edit makes the published snapshot stale. Before this module, the first graph call
//! built inside the request for 25 s, threw the build away at the deadline, and remembered the
//! timeout for good. Now:
//!
//! 1. The first call that sees the change starts **one background build** of the workspace (at
//!    most one per workspace in this process, and the Frontend OS writer lease keeps it the only
//!    writer across processes). It runs with the batch budget and the interactive worker cap.
//! 2. The call waits for it up to its interactive budget. A build that publishes in time gives a
//!    fresh answer. Otherwise the call answers from the last snapshot, marked stale, and the build
//!    keeps running and publishes when it finishes.
//! 3. A timeout is remembered only as the running build itself ([`BackgroundBuild::waited_out`]):
//!    later calls answer stale at once instead of waiting again. When the build ends, nothing of
//!    the timeout is left.
//! 4. The build holds no in-process workspace lock, so readers are never blocked by it. The
//!    Frontend publication is atomic, and snapshot retention never removes a snapshot that is
//!    open in this process.
//! 5. After a publish, the vectors of every embedder of the previous snapshot are carried over by
//!    input hash, with no provider call ([`rmc_runtime_search::embedding_carry`]).
//! 6. A shutdown cancels the build through its budget and joins its thread, so it never leaves a
//!    half-published snapshot or a held lease ([`RuntimeState::shutdown_background_builds`]).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rmc_graph_build::BuildOptions;
use rmc_graph_build::limits::NativeLimits;
use rmc_graph_store::{OpenedSnapshot, WorkspaceEditLease};
use rmc_runtime_search::embedding_carry::{
    EmbeddingCarryReport, carry_embeddings_forward, stored_embedder_versions,
};
use rmc_workspace_fs::{RootIdentity, WorkspaceFs, WorkspaceRel};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{AutoBuildFailureKind, RuntimeState};

/// How long a finished build's failure is reported as the rebuild state of a stale answer. The
/// same span as the failure memory of the gate.
const FAILED_BUILD_REPORT_TTL: Duration = Duration::from_secs(60);

/// At most this many changed files are named in a stale answer; the count names all of them.
pub const DRIFT_FILE_CAP: usize = 20;

fn is_false(value: &bool) -> bool {
    !*value
}

/// The cancel handle of one build. The build arms it with the cancellation of its budget when the
/// budget exists; a cancel that comes first is applied when it is armed, so none is lost.
#[derive(Default)]
pub(crate) struct BuildCancel {
    cancelled: AtomicBool,
    cancel: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl BuildCancel {
    /// Arm with the budget's cancel. Called once, on the build thread, before the build starts.
    pub(crate) fn arm(&self, cancel: impl Fn() + Send + Sync + 'static) {
        let mut slot = self.cancel.lock().unwrap_or_else(PoisonError::into_inner);
        if self.cancelled.load(Ordering::SeqCst) {
            cancel();
        }
        *slot = Some(Box::new(cancel));
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(cancel) = self
            .cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            cancel();
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// One background build of a workspace.
pub(crate) struct BackgroundBuild {
    started: Instant,
    pub(crate) cancel: BuildCancel,
    /// A call waited its whole interactive budget for this build: the timeout, remembered for the
    /// life of this build only. Later calls on a stale snapshot answer stale at once.
    waited_out: AtomicBool,
    done: tokio::sync::watch::Receiver<bool>,
    /// Pending queue handle on `BuildLane` so cancellation immediately evicts
    /// a not-yet-started build without waiting for unrelated workspaces.
    job_id: Mutex<Option<super::BuildLaneJobId>>,
}

impl BackgroundBuild {
    pub(crate) fn started_secs_ago(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub(crate) fn waited_out(&self) -> bool {
        self.waited_out.load(Ordering::SeqCst)
    }

    pub(crate) fn mark_waited_out(&self) {
        self.waited_out.store(true, Ordering::SeqCst);
    }

    /// Wait until the build ends (published, failed or cancelled) or `deadline` passes. `true`:
    /// it ended.
    pub(crate) async fn wait_until(&self, deadline: tokio::time::Instant) -> bool {
        let mut done = self.done.clone();
        // A dropped sender means the job ended, which wakes waiters too.
        tokio::time::timeout_at(deadline, async move {
            let _ = done.wait_for(|done| *done).await;
        })
        .await
        .is_ok()
    }

    fn set_job_id(&self, id: super::BuildLaneJobId) {
        *self.job_id.lock().unwrap_or_else(PoisonError::into_inner) = Some(id);
    }

    fn take_job_id(&self) -> Option<super::BuildLaneJobId> {
        self.job_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// How a background build ended.
#[derive(Debug, Clone)]
enum BuildEnd {
    Published {
        graph_id: String,
        reused: bool,
        embedding_carry: Vec<EmbeddingCarryReport>,
    },
    Failed {
        error: String,
    },
    Cancelled,
}

#[derive(Debug, Clone)]
struct FinishedBuild {
    started: Instant,
    finished: Instant,
    end: BuildEnd,
}

/// The background builds of one runtime: at most one running build per workspace, and the end of
/// the last one.
#[derive(Default)]
pub(crate) struct BackgroundBuilds {
    running: Mutex<HashMap<RootIdentity, Arc<BackgroundBuild>>>,
    finished: Mutex<HashMap<RootIdentity, FinishedBuild>>,
}

impl BackgroundBuilds {
    pub(crate) fn running(&self, identity: RootIdentity) -> Option<Arc<BackgroundBuild>> {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&identity)
            .cloned()
    }

    fn all_running(&self) -> Vec<Arc<BackgroundBuild>> {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    fn finished(&self, identity: RootIdentity) -> Option<FinishedBuild> {
        self.finished
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&identity)
            .cloned()
    }
}

/// Removes the build from the running set and wakes its waiters when the build thread ends, a
/// panic included, so no caller waits for a build that is gone.
struct FinishGuard {
    builds: Arc<BackgroundBuilds>,
    identity: RootIdentity,
    build: Arc<BackgroundBuild>,
    done: tokio::sync::watch::Sender<bool>,
    executed_on_worker: bool,
    end: Option<BuildEnd>,
}

impl Drop for FinishGuard {
    fn drop(&mut self) {
        if self.executed_on_worker {
            // Temporary build allocations and the writer lease have already
            // dropped before `FinishGuard`; trim glibc arenas once on the
            // worker thread before waking waiters.
            let _ = super::reclaim_allocator_memory();
        }
        let recorded_end = if let Some(end) = self.end.take() {
            Some(end)
        } else if self.executed_on_worker {
            Some(BuildEnd::Failed {
                error: "the background graph build stopped unexpectedly".to_string(),
            })
        } else if self.build.cancel.is_cancelled() {
            Some(BuildEnd::Cancelled)
        } else {
            // Enqueue failed before starting (e.g. QueueFull / Closed): remove
            // from `running` without recording a misleading unexpected-stop error.
            None
        };
        if let Some(end) = recorded_end {
            self.builds
                .finished
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(
                    self.identity,
                    FinishedBuild {
                        started: self.build.started,
                        finished: Instant::now(),
                        end,
                    },
                );
        }
        {
            let mut running = self
                .builds
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if running
                .get(&self.identity)
                .is_some_and(|current| Arc::ptr_eq(current, &self.build))
            {
                running.remove(&self.identity);
            }
        }
        let _ = self.done.send(true);
    }
}

/// Owned payload for a queued background build.
///
/// Field declaration order is load-bearing: `lease` is declared BEFORE `guard`
/// so if a queued job is evicted before starting (or fails to enqueue), the OS
/// writer lease is always released BEFORE `FinishGuard::drop` signals `done`.
struct BackgroundJob {
    lease: Option<Arc<WorkspaceEditLease>>,
    runtime: RuntimeState,
    workspace: WorkspaceFs,
    options: BuildOptions,
    limits: NativeLimits,
    fingerprint: Option<String>,
    build: Arc<BackgroundBuild>,
    guard: FinishGuard,
}

impl BackgroundJob {
    fn run(mut self) {
        self.guard.executed_on_worker = true;
        let Some(lease) = self.lease.take() else {
            return;
        };
        self.guard.end = Some(self.runtime.run_background_build(
            &self.workspace,
            lease,
            self.options,
            self.limits,
            self.fingerprint,
            &self.build,
        ));
    }
}

/// The rebuild state that a stale answer reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RebuildState {
    /// A background build of the workspace runs. `waited_out`: a call already waited its whole
    /// budget for it, so calls answer stale at once until it ends.
    Running {
        started_secs_ago: u64,
        #[serde(skip_serializing_if = "is_false")]
        waited_out: bool,
    },
    /// The last build failed a short time ago; the gate does not retry the same source state
    /// until then.
    Failed {
        finished_secs_ago: u64,
        error: String,
    },
    /// No build runs: the next call that needs the graph starts one.
    Idle,
}

/// The background build of one workspace, for `workspace(action="status")`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundBuildStatus {
    /// The current state.
    pub rebuild: RebuildState,
    /// How the last background build of this process ended, when one has ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<BackgroundBuildEnd>,
}

/// How the last background build ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BackgroundBuildEnd {
    /// It published `graph_id` (or found the snapshot current, `reused`), and carried the vectors
    /// of the previous snapshot over.
    Published {
        graph_id: String,
        #[serde(skip_serializing_if = "is_false")]
        reused: bool,
        build_secs: u64,
        finished_secs_ago: u64,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        embedding_carry: Vec<EmbeddingCarryReport>,
    },
    Failed {
        error: String,
        build_secs: u64,
        finished_secs_ago: u64,
    },
    Cancelled {
        build_secs: u64,
        finished_secs_ago: u64,
    },
}

/// What a shutdown did with the running background builds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundShutdownReport {
    /// Builds that were running and were cancelled.
    pub cancelled: usize,
    /// Build threads that ended within the timeout.
    pub joined: usize,
    /// True when a build thread did not end within the timeout.
    pub timed_out: bool,
}

/// The source files of a snapshot that differ from the workspace now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SnapshotDrift {
    /// Changed, removed or unreadable source files of the snapshot, sorted, at most
    /// [`DRIFT_FILE_CAP`].
    pub changed_files: Vec<String>,
    /// Every changed source file, the listed ones too.
    pub changed_file_count: usize,
}

/// Compare every source file of `snap` with the workspace: a file whose length or content hash
/// differs, or that is gone or unreadable, has changed since the snapshot was built. Files the
/// snapshot does not hold (a new file, a manifest, the lock file) are not listed; the caller
/// tells them by a changed fingerprint with no changed file.
pub fn snapshot_drift(snap: &OpenedSnapshot) -> anyhow::Result<SnapshotDrift> {
    let rtxn = snap.read_txn()?;
    let workspace = snap.workspace();
    let mut seen = BTreeSet::new();
    let mut changed = BTreeSet::new();
    for entry in rtxn.source_files()? {
        let (_, fact) = entry?;
        if fact.is_virtual() || !seen.insert(fact.path.clone()) {
            continue;
        }
        if source_changed(
            workspace,
            &fact.path,
            fact.byte_len as u64,
            &fact.content_hash,
        ) {
            changed.insert(fact.path);
        }
    }
    let changed_file_count = changed.len();
    Ok(SnapshotDrift {
        changed_files: changed.into_iter().take(DRIFT_FILE_CAP).collect(),
        changed_file_count,
    })
}

fn source_changed(workspace: &WorkspaceFs, path: &str, byte_len: u64, content_hash: &str) -> bool {
    let Ok(relative) = WorkspaceRel::new(path) else {
        return true;
    };
    match workspace.stat_optional(&relative) {
        Ok(Some(identity)) if identity.size() == byte_len => {}
        _ => return true,
    }
    let Ok(read) = workspace.read_bounded(&relative, byte_len as usize) else {
        return true;
    };
    let bytes = read.into_bytes();
    bytes.len() as u64 != byte_len || format!("{:x}", Sha256::digest(&bytes)) != content_hash
}

#[cfg(test)]
type BackgroundBuildHooks = HashMap<RootIdentity, Box<dyn FnOnce() + Send>>;

#[cfg(test)]
static BACKGROUND_BUILD_HOOKS: std::sync::OnceLock<Mutex<BackgroundBuildHooks>> =
    std::sync::OnceLock::new();

/// Test seam: run `hook` on the build thread of `identity`'s next background build, before the
/// build starts. Keyed by workspace identity, so parallel tests never share one.
#[cfg(test)]
pub(crate) fn on_next_background_build(
    identity: RootIdentity,
    hook: impl FnOnce() + Send + 'static,
) {
    BACKGROUND_BUILD_HOOKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(identity, Box::new(hook));
}

#[cfg(test)]
fn run_background_build_hook(identity: RootIdentity) {
    let hook = BACKGROUND_BUILD_HOOKS.get().and_then(|hooks| {
        hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&identity)
    });
    if let Some(hook) = hook {
        hook();
    }
}

impl RuntimeState {
    /// The running background build of `workspace`, if one runs.
    pub(crate) fn running_background_build(
        &self,
        workspace: &WorkspaceFs,
    ) -> Option<Arc<BackgroundBuild>> {
        self.background_builds.running(workspace.identity())
    }

    /// Start the one background build of `workspace` on its own thread. The caller holds the
    /// workspace exclusive lock and passes the writer `lease`, which the build keeps until it has
    /// published (or failed); the build itself holds no workspace lock.
    pub(crate) fn spawn_background_build(
        &self,
        workspace: &WorkspaceFs,
        lease: Arc<WorkspaceEditLease>,
        options: BuildOptions,
        limits: NativeLimits,
        fingerprint: Option<String>,
    ) -> anyhow::Result<Arc<BackgroundBuild>> {
        let identity = workspace.identity();
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let build = Arc::new(BackgroundBuild {
            started: Instant::now(),
            cancel: BuildCancel::default(),
            waited_out: AtomicBool::new(false),
            done: done_rx,
            job_id: Mutex::new(None),
        });
        {
            let mut running = self
                .background_builds
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = running.get(&identity) {
                // Cannot happen under the exclusive lock and the lease; never start a second one.
                return Ok(Arc::clone(existing));
            }
            running.insert(identity, Arc::clone(&build));
        }
        let guard = FinishGuard {
            builds: Arc::clone(&self.background_builds),
            identity,
            build: Arc::clone(&build),
            done: done_tx,
            executed_on_worker: false,
            end: None,
        };
        let job = BackgroundJob {
            lease: Some(lease),
            runtime: self.clone(),
            workspace: workspace.clone(),
            options,
            limits,
            fingerprint,
            build: Arc::clone(&build),
            guard,
        };
        match self.build_lane.enqueue_detached(move || job.run()) {
            Ok(job_id) => {
                build.set_job_id(job_id);
                // Close the narrow race where cancellation arrived between
                // inserting into `running` and recording `job_id`.
                if build.cancel.is_cancelled()
                    && let Some(id) = build.take_job_id()
                {
                    self.build_lane.cancel_queued(id);
                }
                Ok(build)
            }
            Err(error) => {
                // `job` (its lease and `FinishGuard`) was dropped cleanly
                // outside the queue mutex; the build is out of `running`.
                Err(anyhow::anyhow!("start the background graph build: {error}"))
            }
        }
    }

    /// The body of one background build, on the dedicated build lane.
    fn run_background_build(
        &self,
        workspace: &WorkspaceFs,
        lease: Arc<WorkspaceEditLease>,
        options: BuildOptions,
        limits: NativeLimits,
        fingerprint: Option<String>,
        build: &BackgroundBuild,
    ) -> BuildEnd {
        if build.cancel.is_cancelled() {
            drop(lease);
            return BuildEnd::Cancelled;
        }
        // The embedders of the snapshot that is current now: their vectors are carried over.
        let previous_embedders = self.current_embedders(workspace);
        #[cfg(test)]
        run_background_build_hook(workspace.identity());
        // A cancel that came first is applied when the build arms its budget, so the build stops
        // at its first budget check and publishes nothing.
        let budget_secs = limits.max_elapsed.as_secs();
        let (result, deadline) = self.build_graph_snapshot_with_lease_and_limits_cancellable(
            workspace,
            &lease,
            options,
            limits,
            Some(&build.cancel),
        );
        drop(lease);
        match result {
            Ok(result) => {
                // As the interactive build did: unblock pending reads, keep external baselines.
                self.edit_sessions.clear_pending_root(workspace);
                let embedding_carry = if result.reused {
                    Vec::new()
                } else {
                    self.carry_embeddings_after_publish(workspace, &previous_embedders, &|| {
                        build.cancel.is_cancelled()
                    })
                };
                BuildEnd::Published {
                    graph_id: result.graph_id,
                    reused: result.reused,
                    embedding_carry,
                }
            }
            Err(_) if build.cancel.is_cancelled() => BuildEnd::Cancelled,
            Err(error) => {
                if let Some(setup) =
                    super::coordination::classify_setup_error(self, workspace, &error)
                {
                    let message = setup.to_string();
                    self.record_auto_build_failure(
                        workspace,
                        fingerprint,
                        AutoBuildFailureKind::SetupRequired { setup },
                    );
                    return BuildEnd::Failed { error: message };
                }
                let message = if deadline {
                    format!(
                        "the background graph build ran out of its batch budget ({budget_secs} s): {error:#}"
                    )
                } else {
                    format!("{error:#}")
                };
                tracing::warn!(
                    workspace = %workspace.admitted_label().display(),
                    error = %message,
                    "background hypergraph build failed; caching the failure for this source state"
                );
                self.record_auto_build_failure(
                    workspace,
                    fingerprint,
                    AutoBuildFailureKind::BuildFailed {
                        message: message.clone(),
                    },
                );
                BuildEnd::Failed { error: message }
            }
        }
    }

    /// Whether a background build of `workspace` runs now.
    pub fn background_build_running(&self, workspace: &WorkspaceFs) -> bool {
        self.running_background_build(workspace).is_some()
    }

    /// The embedders with vectors in the current snapshot of `workspace` (none without one).
    /// Blocking: it reads the embedding cache of the snapshot.
    pub fn current_embedders(&self, workspace: &WorkspaceFs) -> BTreeSet<String> {
        self.workspace_graph_store(workspace)
            .ok()
            .and_then(|store| rmc_graph_store::open_current(&store).ok().flatten())
            .and_then(|snapshot| stored_embedder_versions(&snapshot).ok())
            .unwrap_or_default()
    }

    /// Carry the vectors of `embedders` into the snapshot that is current now (proposal 8.4): by
    /// input hash, from the earlier snapshots of the workspace, with no provider call.
    pub fn carry_embeddings_after_publish(
        &self,
        workspace: &WorkspaceFs,
        embedders: &BTreeSet<String>,
        cancelled: &dyn Fn() -> bool,
    ) -> Vec<EmbeddingCarryReport> {
        if embedders.is_empty() {
            return Vec::new();
        }
        let Some(snapshot) = self
            .workspace_graph_store(workspace)
            .ok()
            .and_then(|store| rmc_graph_store::open_current(&store).ok().flatten())
        else {
            return Vec::new();
        };
        carry_embeddings_forward(&snapshot, embedders, &self.profile_registry, cancelled)
    }

    /// The error of the last background build of `workspace`, when it failed.
    pub(crate) fn last_background_build_error(&self, workspace: &WorkspaceFs) -> Option<String> {
        match self.background_builds.finished(workspace.identity()) {
            Some(FinishedBuild {
                end: BuildEnd::Failed { error },
                ..
            }) => Some(error),
            _ => None,
        }
    }

    /// The rebuild state of `workspace`, for a stale answer.
    pub fn rebuild_state(&self, workspace: &WorkspaceFs) -> RebuildState {
        if let Some(build) = self.running_background_build(workspace) {
            return RebuildState::Running {
                started_secs_ago: build.started_secs_ago(),
                waited_out: build.waited_out(),
            };
        }
        match self.background_builds.finished(workspace.identity()) {
            Some(FinishedBuild {
                finished,
                end: BuildEnd::Failed { error },
                ..
            }) if finished.elapsed() < FAILED_BUILD_REPORT_TTL => RebuildState::Failed {
                finished_secs_ago: finished.elapsed().as_secs(),
                error,
            },
            _ => RebuildState::Idle,
        }
    }

    /// The background build of `workspace` for `workspace(action="status")`: `None` when this
    /// process never built it in the background.
    pub fn background_build_status(
        &self,
        workspace: &WorkspaceFs,
    ) -> Option<BackgroundBuildStatus> {
        let last = self
            .background_builds
            .finished(workspace.identity())
            .map(|finished| {
                let build_secs = finished
                    .finished
                    .saturating_duration_since(finished.started)
                    .as_secs();
                let finished_secs_ago = finished.finished.elapsed().as_secs();
                match finished.end {
                    BuildEnd::Published {
                        graph_id,
                        reused,
                        embedding_carry,
                    } => BackgroundBuildEnd::Published {
                        graph_id,
                        reused,
                        build_secs,
                        finished_secs_ago,
                        embedding_carry,
                    },
                    BuildEnd::Failed { error } => BackgroundBuildEnd::Failed {
                        error,
                        build_secs,
                        finished_secs_ago,
                    },
                    BuildEnd::Cancelled => BackgroundBuildEnd::Cancelled {
                        build_secs,
                        finished_secs_ago,
                    },
                }
            });
        let rebuild = self.rebuild_state(workspace);
        (last.is_some() || rebuild != RebuildState::Idle)
            .then_some(BackgroundBuildStatus { rebuild, last })
    }

    /// Wait until no background build of `workspace` runs, at most `timeout`. `true`: none runs.
    pub async fn wait_for_background_build(
        &self,
        workspace: &WorkspaceFs,
        timeout: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while let Some(build) = self.running_background_build(workspace) {
            if !build.wait_until(deadline).await {
                return false;
            }
        }
        true
    }

    /// Signal cancellation on `build` and immediately evict it from the build
    /// lane if it has not yet started executing.
    fn cancel_and_evict_build(&self, build: &BackgroundBuild) {
        build.cancel.cancel();
        if let Some(id) = build.take_job_id() {
            self.build_lane.cancel_queued(id);
        }
    }

    /// Signal every currently running background build and evict queued ones
    /// immediately before acquiring global workspace locks (`clear(All)`).
    pub(crate) fn cancel_all_background_builds_now(&self) {
        for build in self.background_builds.all_running() {
            self.cancel_and_evict_build(&build);
        }
    }

    /// Cancel the background build of `workspace`, if one runs, and wait for it to end,
    /// at most `timeout`. `true`: no build runs any more.
    pub async fn cancel_background_build(
        &self,
        workspace: &WorkspaceFs,
        timeout: Duration,
    ) -> bool {
        let Some(build) = self.running_background_build(workspace) else {
            return true;
        };
        self.cancel_and_evict_build(&build);
        join_build(build, tokio::time::Instant::now() + timeout).await
    }

    /// Cancel every running background build and wait for them to end within `timeout`. A cancelled
    /// build stops at its next budget check (or is evicted immediately if still queued): before
    /// publication it publishes nothing, and at the publication boundary the Frontend restores the
    /// publication marker. Its lease is released before its completion is signaled.
    pub async fn shutdown_background_builds(&self, timeout: Duration) -> BackgroundShutdownReport {
        let builds = self.background_builds.all_running();
        for build in &builds {
            self.cancel_and_evict_build(build);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut report = BackgroundShutdownReport {
            cancelled: builds.len(),
            joined: 0,
            timed_out: false,
        };
        for build in builds {
            if join_build(build, deadline).await {
                report.joined += 1;
            } else {
                report.timed_out = true;
            }
        }
        report
    }

    /// Test seam: the wait of the gate for this runtime, instead of `RMC_AUTO_BUILD_TIMEOUT_SECS`.
    /// Per runtime, so tests never change a process-wide variable.
    #[doc(hidden)]
    pub fn set_auto_build_wait_for_test(&self, wait: Option<Duration>) {
        *self
            .auto_build_wait
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = wait;
    }

    pub(crate) fn auto_build_wait_override(&self) -> Option<Duration> {
        *self
            .auto_build_wait
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Wait for `build` to end on the reusable build lane, until `deadline`. `true`: it ended.
async fn join_build(build: Arc<BackgroundBuild>, deadline: tokio::time::Instant) -> bool {
    build.wait_until(deadline).await
}

#[cfg(test)]
#[path = "../tests/state_freshness_tests.rs"]
mod tests;
