use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::ArtifactRoot;
use crate::state::{
    BackgroundShutdownReport, ProfileRegistry, RuntimeClearRequest, RuntimeClearScope, RuntimeState,
};
use crate::sync::SyncManager;

/// Top-level MCP server runtime combining [`RuntimeState`], background sync tasks, and shutdown signaling.
pub struct ServerRuntime {
    state: RuntimeState,
    shutdown_tx: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl ServerRuntime {
    pub fn new(sync_interval_secs: u64, artifact_root: ArtifactRoot) -> anyhow::Result<Self> {
        Self::with_sync_manager(
            Arc::new(SyncManager::with_defaults(sync_interval_secs)),
            artifact_root,
        )
    }

    pub fn with_sync_manager(
        sync_manager: Arc<SyncManager>,
        artifact_root: ArtifactRoot,
    ) -> anyhow::Result<Self> {
        Self::with_sync_manager_and_policies(
            sync_manager,
            crate::BuildInputPolicy::default(),
            artifact_root,
        )
    }

    /// Build the server with the host-selected build-input policy, which every graph build and edit
    /// plans from; no tool request can change it.
    pub fn with_sync_manager_and_policies(
        sync_manager: Arc<SyncManager>,
        build_input_policy: crate::BuildInputPolicy,
        artifact_root: ArtifactRoot,
    ) -> anyhow::Result<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        Ok(Self {
            state: RuntimeState::with_sync_manager_and_policies(
                sync_manager,
                build_input_policy,
                artifact_root,
            )?,
            shutdown_tx,
            tasks: Mutex::new(Vec::new()),
        })
    }

    /// Attach a host-loaded [`ProfileRegistry`] to this server runtime.
    #[must_use]
    pub fn with_profile_registry(mut self, profile_registry: Arc<ProfileRegistry>) -> Self {
        self.state = self.state.with_profile_registry(profile_registry);
        self
    }

    pub fn state(&self) -> RuntimeState {
        self.state.clone()
    }

    pub fn start_background_sync(&self) {
        let Some(sync_manager) = self.state.sync_manager().cloned() else {
            return;
        };
        if self
            .state
            .background_sync_flags()
            .0
            .swap(true, Ordering::SeqCst)
        {
            return;
        }

        self.state
            .background_sync_flags()
            .1
            .store(true, Ordering::SeqCst);

        let shutdown = self.shutdown_tx.subscribe();
        let running = Arc::clone(self.state.background_sync_flags().1);
        let handle = tokio::spawn(async move {
            sync_manager.run_until_shutdown(shutdown).await;
            running.store(false, Ordering::SeqCst);
        });

        self.tasks
            .lock()
            .expect("runtime task mutex poisoned")
            .push(handle);
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub async fn wait_for_tasks(&self, timeout: Duration) -> RuntimeTaskReport {
        let mut handles = {
            let mut tasks = self.tasks.lock().expect("runtime task mutex poisoned");
            tasks.drain(..).collect::<Vec<_>>()
        };

        let mut report = RuntimeTaskReport {
            tasks_total: handles.len(),
            tasks_completed: 0,
            tasks_aborted: 0,
            join_errors: 0,
            timed_out: false,
            background_builds: BackgroundShutdownReport {
                cancelled: 0,
                joined: 0,
                timed_out: false,
            },
        };

        let deadline = tokio::time::Instant::now() + timeout;
        while let Some(mut handle) = handles.pop() {
            if tokio::time::Instant::now() >= deadline {
                handle.abort();
                handles.push(handle);
                report.timed_out = true;
                break;
            }

            match tokio::time::timeout_at(deadline, &mut handle).await {
                Ok(Ok(())) => report.tasks_completed += 1,
                Ok(Err(_)) => report.join_errors += 1,
                Err(_) => {
                    handle.abort();
                    handles.push(handle);
                    report.timed_out = true;
                    break;
                }
            }
        }

        if report.timed_out {
            for handle in handles {
                if !handle.is_finished() {
                    handle.abort();
                    report.tasks_aborted += 1;
                }
            }
            self.state
                .background_sync_flags()
                .1
                .store(false, Ordering::SeqCst);
        }

        report
    }

    pub async fn shutdown_gracefully(&self, timeout: Duration) -> RuntimeTaskReport {
        self.request_shutdown();
        let mut report = self.wait_for_tasks(timeout).await;
        // On-point slice 2: cancel the background graph builds and join their threads, so the
        // process exit never cuts one off at its publication and no writer lease stays held.
        report.background_builds = self.state.shutdown_background_builds(timeout).await;
        let _ = self
            .state
            .clear(RuntimeClearRequest {
                scope: RuntimeClearScope::All,
                workspace: None,
            })
            .await;
        let _ = tokio::time::timeout(timeout, self.state.shutdown_build_lane()).await;
        report
    }
}

/// Summary of background tasks drained or aborted during [`ServerRuntime::shutdown_gracefully`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuntimeTaskReport {
    pub tasks_total: usize,
    pub tasks_completed: usize,
    pub tasks_aborted: usize,
    pub join_errors: usize,
    pub timed_out: bool,
    /// The background graph builds that the shutdown cancelled and joined (on-point slice 2).
    pub background_builds: BackgroundShutdownReport,
}

#[cfg(test)]
#[path = "../tests/server_tests.rs"]
mod tests;
