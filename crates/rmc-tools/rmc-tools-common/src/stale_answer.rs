//! The one stale marker of `discover` and `observe` (on-point slice 2, proposal section 8, item 1).
//!
//! After a source edit the gate answers from the last published snapshot while a background build
//! runs. Such an answer always carries this marker, as an advisory diagnostic in the
//! `request_notice` pattern of slice 1: it never changes the status, and it names the changed
//! files, the two fingerprints, and the rebuild state. The JSON is the same in both tools:
//! `{"kind": "stale_answer", ...}`.

use std::collections::BTreeSet;

use rmc_graph_store::OpenedSnapshot;
use rmc_runtime::{RebuildState, RuntimeState, SetupRequired, snapshot_drift};
use serde::Serialize;

use crate::response::{CaptureStep, SetupAction};
use crate::wire_shape::WirePage;

fn is_false(value: &bool) -> bool {
    !*value
}

/// Maximum number of `changed_files` or `new_files` listed inline in a [`StaleAnswer`] (kNN fix
/// 6.1, freshness proposal §3.2: first 10 plus the total count).
pub const STALE_FILE_CAP: usize = 10;

/// The rebuild state carried by a [`StaleAnswer`]: running, failed, idle, or blocked on a setup
/// step (kNN fix 6.1: replaces the separate prose `rebuild_blocked` field so the capture command
/// and reason never repeat).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StaleRebuild {
    Running {
        started_secs_ago: u64,
        #[serde(skip_serializing_if = "is_false")]
        waited_out: bool,
    },
    Failed {
        finished_secs_ago: u64,
        error: String,
    },
    Idle,
    Blocked {
        blocked_by: &'static str,
        reason: &'static str,
    },
}

impl From<RebuildState> for StaleRebuild {
    fn from(state: RebuildState) -> Self {
        match state {
            RebuildState::Running {
                started_secs_ago,
                waited_out,
            } => Self::Running {
                started_secs_ago,
                waited_out,
            },
            RebuildState::Failed {
                finished_secs_ago,
                error,
            } => Self::Failed {
                finished_secs_ago,
                error,
            },
            RebuildState::Idle => Self::Idle,
        }
    }
}

/// An answer read from a snapshot that is older than the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StaleAnswer {
    /// The first 12 hex digits of the snapshot's fingerprint.
    pub snapshot_fingerprint: String,
    /// The first 12 hex digits of the workspace's fingerprint now.
    pub workspace_fingerprint: String,
    /// The source files of the snapshot that changed (or went) since it was built, sorted, at
    /// most [`rmc_runtime::DRIFT_FILE_CAP`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    /// Every changed source file of the snapshot.
    pub changed_file_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_files_page: Option<WirePage>,
    /// No source file of the snapshot changed, yet the fingerprint did: a Cargo manifest, the lock
    /// file, the build configuration, or a new source file.
    #[serde(skip_serializing_if = "is_false")]
    pub other_inputs_changed: bool,
    /// The background rebuild of the workspace (or why it is blocked).
    pub rebuild: StaleRebuild,
    /// The capture that unblocks the rebuild (on-point slice 4b): the command, its `--workspace`
    /// and `--output` paths, and the new source files it must declare. This is the single place
    /// where the `rmc-input-capture` command and `new_files` appear.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureStep>,
    /// The step that rebuilds now, instead of waiting for the background rebuild; the capture
    /// (`capture_unit_inputs`) when no rebuild can start without it.
    pub setup_action: SetupAction,
    /// One short sentence describing the stale state, without repeating file lists or commands.
    pub message: String,
}

impl StaleAnswer {
    /// The marker of an answer read from `snap` while the workspace has `current_fingerprint`
    /// (empty when it could not be computed). `workspace` is the workspace as the request named
    /// it. Reads every source file of the snapshot once (to name the changed ones).
    pub fn of(
        runtime: &RuntimeState,
        snap: &OpenedSnapshot,
        current_fingerprint: &str,
        workspace: &str,
    ) -> Self {
        let mut drift = snapshot_drift(snap).unwrap_or_default();
        drift.changed_files.truncate(STALE_FILE_CAP);
        let rebuild = StaleRebuild::from(runtime.rebuild_state(snap.workspace()));
        let other_inputs_changed = drift.changed_file_count == 0;
        let changed_files_truncated = drift.changed_file_count > drift.changed_files.len();
        let changed_files_page = changed_files_truncated.then(|| {
            WirePage::from_cut_list(
                (!drift.changed_files.is_empty()).then_some(drift.changed_files.len()),
                Some(drift.changed_file_count),
                true,
            )
            .with_order_by("path")
        });
        let message = stale_message(
            drift.changed_file_count,
            other_inputs_changed,
            !current_fingerprint.is_empty(),
            &rebuild,
        );
        Self {
            snapshot_fingerprint: short(snap.fingerprint()),
            workspace_fingerprint: short(current_fingerprint),
            changed_files: drift.changed_files,
            changed_file_count: drift.changed_file_count,
            changed_files_page,
            other_inputs_changed,
            rebuild,
            capture: None,
            setup_action: SetupAction::workspace_prepare(workspace),
            message,
        }
    }

    /// The same marker when no rebuild can start until the unit inputs are captured (they are
    /// missing, or a new source file is not in them): sets `rebuild` to `blocked`, names the
    /// capture step once in `capture`, and sets `setup_action` to `capture_unit_inputs`.
    pub fn blocked_by(
        mut self,
        setup: &SetupRequired,
        mut new_files: Vec<String>,
        new_file_count: usize,
    ) -> Self {
        new_files.truncate(STALE_FILE_CAP);
        self.rebuild = StaleRebuild::Blocked {
            blocked_by: setup.reason.next_step(),
            reason: setup.reason.code(),
        };
        self.setup_action = SetupAction::host_action(setup.reason.next_step());
        self.capture = CaptureStep::of(setup, new_files, new_file_count);
        self.message = match &setup.reason {
            rmc_runtime::SetupReason::InputsRecaptured(_) => {
                "answered from the last published snapshot; rebuild waiting for workspace(action=\"prepare\")".to_string()
            }
            reason
                if reason
                    .plan_trigger()
                    .is_some_and(|trigger| trigger.starts_with("static plan refused:")) =>
            {
                "answered from the last published snapshot; automatic static planning refused the plan change — rebuild blocked until unit inputs are captured".to_string()
            }
            reason
                if reason
                    .plan_trigger()
                    .is_some_and(|trigger| trigger != "no plan side file") =>
            {
                "answered from the last published snapshot; Cargo plan changed — rebuild blocked until unit inputs are captured".to_string()
            }
            _ => {
                "answered from the last published snapshot; rebuild blocked until unit inputs are captured".to_string()
            }
        };
        self
    }

    /// The marker as one diagnostic object, for a response that holds diagnostics as JSON.
    pub fn diagnostic(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or_default();
        if let Some(object) = value.as_object_mut() {
            object.insert("kind".to_string(), serde_json::Value::from("stale_answer"));
        }
        value
    }
}

/// Whether a stale snapshot is still answered, with the marker blocked by the capture, while
/// `reason` stops every rebuild: the unit inputs are missing, or a source file is new or gone
/// (on-point slice 4b: a new file no longer refuses every read until a capture runs). An input
/// file that cannot be read, or that holds a new capture, still refuses.
pub fn answers_stale_until_captured(reason: &rmc_runtime::SetupReason) -> bool {
    matches!(
        reason,
        rmc_runtime::SetupReason::MissingInputs | rmc_runtime::SetupReason::SourcesChanged(_)
    )
}

/// The Rust source files of `snap`'s workspace that the snapshot does not hold: files added since
/// it was built (on-point slice 4b), which a unit-input capture must declare. Sorted, at most
/// [`rmc_runtime::DRIFT_FILE_CAP`], with the count of all. The walk is the fingerprint's own
/// (`observe_workspace_sources`, its exclusions and limits); it reads no file.
pub fn new_source_files(snap: &OpenedSnapshot) -> (Vec<String>, usize) {
    let held: BTreeSet<String> = snap
        .read_txn()
        .ok()
        .and_then(|txn| {
            txn.source_files().ok().map(|rows| {
                rows.filter_map(Result::ok)
                    .map(|(_, fact)| fact.path)
                    .collect()
            })
        })
        .unwrap_or_default();
    let mut new = BTreeSet::new();
    let _ = rmc_graph_store::observe_workspace_sources(
        snap.workspace(),
        None,
        |path, _| {
            let text = path.to_string_lossy().replace('\\', "/");
            if path.extension().is_some_and(|ext| ext == "rs") && !held.contains(&text) {
                new.insert(text);
            }
            false
        },
        |_, _| Ok(()),
    );
    let count = new.len();
    (new.into_iter().take(STALE_FILE_CAP).collect(), count)
}

fn short(fingerprint: &str) -> String {
    if fingerprint.is_empty() {
        "unknown".to_string()
    } else {
        fingerprint.chars().take(12).collect()
    }
}

/// One short sentence describing the stale snapshot and rebuild state, without repeating file
/// lists, error prose, or setup commands already held in structured fields (kNN fix 6.1).
fn stale_message(
    count: usize,
    other_inputs_changed: bool,
    fingerprint_known: bool,
    rebuild: &StaleRebuild,
) -> String {
    if !fingerprint_known {
        return "answered from the last published snapshot; the workspace fingerprint could not be computed, so this answer may be stale".to_string();
    }
    let scope = if other_inputs_changed {
        "non-source inputs changed".to_string()
    } else if count == 1 {
        "1 changed source file".to_string()
    } else {
        format!("{count} changed source files")
    };
    let tail = match rebuild {
        StaleRebuild::Running { .. } => "a background rebuild is running",
        StaleRebuild::Failed { .. } => "the last background rebuild failed",
        StaleRebuild::Idle => "rows in changed files may be out of date",
        StaleRebuild::Blocked { .. } => "rebuild blocked until unit inputs are captured",
    };
    format!("answered from the last published snapshot ({scope}); {tail}")
}

#[cfg(test)]
#[path = "../tests/stale_answer_tests.rs"]
mod tests;
