//! Out-of-band edit baselines, drift counts, and compact status reports.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use rmc_workspace_fs::{MAX_HASH_BYTES, MAX_READ_BYTES, WorkspaceFs, WorkspaceRel};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{EditSessionRegistry, admit_workspace};

fn is_zero(value: &usize) -> bool {
    *value == 0
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Cap on the number of changed read-set files an [`ExternalEditState`] enumerates (PR-16). The
/// load-bearing signals are the `externally_dirty` bool + the epoch; the file list is a bounded
/// diagnostic sample. The uncapped [`ExternalEditState::changed_files_total_count`] names the real dirty
/// count so the sample never implies exhaustiveness.
pub(super) const EXTERNAL_CHANGED_FILES_CAP: usize = 50;

/// Private per-workspace record of the read-set fingerprints the SYSTEM has observed (via simulate
/// reads / post-apply refresh) plus a monotonic external-edit epoch — the PR-16 out-of-band edit
/// detection state. Kept behind the [`EditSessionRegistry`]'s `external` mutex.
#[derive(Debug, Clone, Default)]
pub(super) struct ExternalEditRecord {
    /// workspace-rel path -> hex(sha256) the system last recorded for that file (its baseline).
    baseline: BTreeMap<String, String>,
    /// workspace-rel path -> current hash for external drift already counted but not yet re-baselined.
    /// This prevents repeated refused simulate/act attempts from inflating the epoch for the same dirty
    /// bytes; if the external writer changes the file again before a successful observation, the new
    /// hash is counted as a new observation.
    observed_drift: BTreeMap<String, String>,
    /// Monotonic per-workspace counter, bumped when a real edit path observes a tracked file changed
    /// since it was last recorded: successful `record_read_set` re-observation, `ExternalDrift`, or a
    /// token-bearing `act` disk-hash drift. The bump lives here (lock-serialized with `act`) and NOT in
    /// the PURE `external_edit_state` detection, so a concurrent status poll during an in-flight `act`
    /// can never inflate it. The live real-time signal is `externally_dirty`, recomputed from disk by
    /// `external_edit_state`.
    epoch: u64,
}

/// Public, `Serialize` DTO of the current out-of-band ("external") edit state for a workspace (PR-16):
/// whether any file the verbs read/touched has been edited DIRECTLY on disk (outside the edit path)
/// since the system last observed it, a capped sample + uncapped count of which files drifted, and
/// the external-edit episode count.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExternalEditState {
    /// Any recorded read-set file differs from its baseline (changed/created/deleted OUTSIDE the edit
    /// path since the system last observed it).
    pub externally_dirty: bool,
    /// The workspace-rel read-set files that changed vs baseline (sorted, capped at
    /// `EXTERNAL_CHANGED_FILES_CAP`).
    pub changed_files: Vec<String>,
    /// Uncapped count of workspace-rel read-set files that changed vs baseline. This can exceed
    /// [`changed_files`](Self::changed_files)' length when the changed-file sample is capped.
    #[serde(skip_serializing_if = "is_zero")]
    pub changed_files_total_count: usize,
    /// Cap applied to [`changed_files`](Self::changed_files). Omitted when clean so default status
    /// payloads stay compact.
    #[serde(skip_serializing_if = "is_zero")]
    pub changed_files_cap: usize,
    /// Whether [`changed_files`](Self::changed_files) is a truncated sample.
    #[serde(skip_serializing_if = "is_false")]
    pub changed_files_truncated: bool,
    /// The external-edit epoch — the count of external edits OBSERVED by real edit paths. A coarse,
    /// lock-serialized counter; `externally_dirty` is the live real-time flag. Because status detection
    /// is pure, a file edited externally reads as `externally_dirty` with the epoch UNCHANGED until a
    /// later simulate/act path observes the drift.
    pub external_edit_epoch: u64,
}

/// Cap on how many drifted files the compact `runtime_status` summary and the read-side diagnostics
/// (observe/discover) enumerate (PR-17) — a small, status-friendly slice of the (already ≤
/// [`EXTERNAL_CHANGED_FILES_CAP`]) [`ExternalEditState::changed_files`]. The `externally_dirty` bool +
/// the remediation sentence carry the actionable signal; this is only a bounded sample.
pub(super) const EXTERNAL_STATUS_FILES_CAP: usize = 20;

/// Cap on how many drifted files the one-line [`ExternalEditState::remediation`] sentence names inline
/// before summarizing the rest as "and N more" (PR-17) — keeps the guidance one compact sentence.
const EXTERNAL_REMEDIATION_FILES_CAP: usize = 10;

impl ExternalEditState {
    /// The uncapped number of changed read-set files. Falls back to the sample length for tests or
    /// compatibility callers that construct a dirty state manually without filling the PR-17 count.
    pub fn total_changed_files(&self) -> usize {
        self.changed_files_total_count.max(self.changed_files.len())
    }

    /// Cap used for the compact status / observe / discover changed-file samples.
    pub fn status_files_cap(&self) -> usize {
        if self.externally_dirty {
            EXTERNAL_STATUS_FILES_CAP
        } else {
            0
        }
    }

    /// A compact, capped (≤ [`EXTERNAL_STATUS_FILES_CAP`]) sample of the workspace-rel read-set files
    /// that drifted on disk out-of-band — for the `runtime_status` summary and the read-side
    /// (observe/discover) diagnostics (PR-17). Empty when the workspace is clean. Shared so all three
    /// surfaces enumerate the SAME bounded slice.
    pub fn status_files(&self) -> Vec<String> {
        self.changed_files
            .iter()
            .take(EXTERNAL_STATUS_FILES_CAP)
            .cloned()
            .collect()
    }

    /// Whether the compact status / observe / discover changed-file sample is truncated.
    pub fn status_files_truncated(&self) -> bool {
        self.total_changed_files() > self.status_files().len()
    }

    /// One compact, actionable remediation sentence for an out-of-band ("external") dirty workspace
    /// (PR-17), or `None` when the workspace is clean ([`externally_dirty`](Self::externally_dirty) is
    /// `false`). Names how many recorded read-set files drifted (with a capped inline file list) and the
    /// remedies: re-simulate a deferred plan, rebuild the graph if structure changed, and/or run
    /// external evaluation. Shared by observe, discover, and `runtime_status` so all three emit
    /// IDENTICAL guidance.
    pub fn remediation(&self) -> Option<String> {
        if !self.externally_dirty {
            return None;
        }
        let shown: Vec<&str> = self
            .changed_files
            .iter()
            .take(EXTERNAL_REMEDIATION_FILES_CAP)
            .map(String::as_str)
            .collect();
        let count = self.total_changed_files();
        let overflow = count.saturating_sub(shown.len());
        let mut files = shown.join(", ");
        if overflow > 0 {
            files.push_str(&format!(", and {overflow} more"));
        }
        let (noun, verb) = if count == 1 {
            ("file", "was")
        } else {
            ("files", "were")
        };
        Some(format!(
            "{count} {noun} {verb} edited directly on disk (outside the edit surface) since they were \
             last observed: {files}; re-simulate to refresh any deferred plan, rebuild the graph \
             (workspace(action=\"prepare\")) if structure changed, then run any external evaluation you need."
        ))
    }
}

impl EditSessionRegistry {
    /// Record the read-set fingerprints the SYSTEM just observed for `workspace` (PR-16), and advance
    /// the external-edit `epoch` when a re-observation shows a tracked file changed since it was last
    /// recorded.
    ///
    /// For each `(rel, new_hash)`: if the baseline ALREADY holds `rel` with a DIFFERENT hash, an
    /// external edit landed between the previous record and now → bump `epoch` once; then store
    /// `baseline[rel] = new_hash`. A brand-new `rel` just inserts (no bump). Creates the record if
    /// absent. `base_hashes` is the current-disk read-set a `simulate` just hashed
    /// ([`crate::edit_plan::plan_base_hashes`]); `simulate` holds the same workspace exclusive lock
    /// as `act`, so bumping HERE is race-free — a detection-time bump could be
    /// inflated by a concurrent status poll during an in-flight `act`, this cannot.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn record_read_set(&self, workspace: &Path, base_hashes: &BTreeMap<String, String>) {
        if let Some(root) = admit_workspace(workspace) {
            self.record_read_set_root(&root, base_hashes);
        }
    }

    #[doc(hidden)]
    pub fn record_read_set_root(
        &self,
        workspace: &WorkspaceFs,
        base_hashes: &BTreeMap<String, String>,
    ) {
        let key = workspace.identity();
        let mut external = self
            .external
            .lock()
            .expect("edit-session external-set mutex poisoned");
        let record = external.entry(key).or_default();
        for (rel, new_hash) in base_hashes {
            // Re-observing a tracked file with a different hash means an external edit landed since the
            // system last recorded it → count that episode. A brand-new file just gets a baseline.
            let changed = record
                .baseline
                .get(rel)
                .is_some_and(|old_hash| old_hash != new_hash);
            if changed {
                if record.observed_drift.get(rel) != Some(new_hash) {
                    record.epoch += 1;
                }
            }
            record.baseline.insert(rel.clone(), new_hash.clone());
            record.observed_drift.remove(rel);
        }
    }

    /// Count external drift observed by a real edit path that could not successfully re-baseline
    /// (for example `ExternalDrift` from `simulate`, or token disk-hash drift from a deferred `act`).
    ///
    /// Only tracked paths whose CURRENT disk hash differs from the external baseline advance the epoch.
    /// That keeps in-session edits already absorbed by `refresh_read_set` from being counted as
    /// external, and de-duplicates repeated observations of the same dirty bytes until a successful
    /// `record_read_set` or `refresh_read_set` clears the dirty observation.
    ///
    /// Best effort (review R2 finding 6): every caller is a refusal path, so a tracked path that
    /// cannot be hashed now (a directory, a special file, a file over the hash bound) is logged and
    /// skipped, and the caller's refusal still reaches the client.
    #[doc(hidden)]
    pub fn record_observed_external_drift(
        &self,
        workspace: &WorkspaceFs,
        paths: &BTreeSet<String>,
    ) {
        if paths.is_empty() {
            return;
        }
        let key = workspace.identity();
        let mut external = self
            .external
            .lock()
            .expect("edit-session external-set mutex poisoned");
        let Some(record) = external.get_mut(&key) else {
            return;
        };
        for rel in paths {
            let Some(base_hash) = record.baseline.get(rel) else {
                continue;
            };
            let current_hash = match hash_workspace_file(workspace, Path::new(rel)) {
                Ok(hash) => hash,
                Err(error) => {
                    tracing::warn!(path = %rel, error = %format!("{error:#}"), "observed external drift: a tracked file cannot be hashed");
                    continue;
                }
            };
            if current_hash != *base_hash && record.observed_drift.get(rel) != Some(&current_hash) {
                record.epoch += 1;
                record.observed_drift.insert(rel.clone(), current_hash);
            }
        }
    }

    /// Detect out-of-band edits to `workspace`'s recorded read-set (PR-16) — the on-demand, PURE probe
    /// `runtime_status` consults.
    ///
    /// Re-hashes every baselined file from CURRENT disk (via `hash_file`, the same hasher the plan-token
    /// read-set uses) under the CANONICAL root and collects each `rel` whose current hash differs from
    /// its baseline. PURE — it never mutates the record: the `epoch` is advanced only by edit paths
    /// that actually observe drift ([`record_read_set`](Self::record_read_set) or
    /// [`record_observed_external_drift`](Self::record_observed_external_drift)), so a concurrent status
    /// poll during an in-flight `act` (which writes files, then only later refreshes) can never inflate
    /// it. Reads use the same root capability that keys the baseline. Returns the clean default (`false`,
    /// empty, `0`) when nothing is tracked yet (and does NOT create an entry).
    pub fn external_edit_state(&self, workspace: &Path) -> ExternalEditState {
        let Some(root) = admit_workspace(workspace) else {
            return ExternalEditState {
                externally_dirty: true,
                ..ExternalEditState::default()
            };
        };
        self.external_edit_state_root(&root)
    }

    /// Return the uncapped set of tracked baseline paths whose current disk hash differs from
    /// their recorded baseline (or cannot be hashed). Pure — does not mutate `epoch` or baselines.
    #[doc(hidden)]
    pub fn drifted_baseline_paths(&self, workspace: &WorkspaceFs) -> BTreeSet<String> {
        let key = workspace.identity();
        let external = self
            .external
            .lock()
            .expect("edit-session external-set mutex poisoned");
        let Some(record) = external.get(&key) else {
            return BTreeSet::new();
        };
        record
            .baseline
            .iter()
            .filter_map(|(rel, base_hash)| {
                let differs = hash_workspace_file(workspace, Path::new(rel))
                    .map_or(true, |current| current != *base_hash);
                differs.then(|| rel.clone())
            })
            .collect()
    }

    #[doc(hidden)]
    pub fn external_edit_state_root(&self, workspace: &WorkspaceFs) -> ExternalEditState {
        let key = workspace.identity();
        let external = self
            .external
            .lock()
            .expect("edit-session external-set mutex poisoned");
        let Some(record) = external.get(&key) else {
            // Nothing tracked for this workspace yet — nothing can be externally dirty.
            return ExternalEditState {
                externally_dirty: false,
                changed_files: Vec::new(),
                changed_files_total_count: 0,
                changed_files_cap: 0,
                changed_files_truncated: false,
                external_edit_epoch: 0,
            };
        };

        // BTreeMap iterates in sorted key order, so `changed` is already sorted. Read through the
        // identity-bound capability used to seed the baseline.
        let mut changed: Vec<String> = Vec::new();
        let mut changed_total = 0usize;
        for (rel, base_hash) in &record.baseline {
            let differs = hash_workspace_file(workspace, Path::new(rel))
                .map_or(true, |current| current != *base_hash);
            if differs {
                changed_total += 1;
                if changed.len() < EXTERNAL_CHANGED_FILES_CAP {
                    changed.push(rel.clone());
                }
            }
        }
        ExternalEditState {
            externally_dirty: changed_total > 0,
            changed_files: changed,
            changed_files_total_count: changed_total,
            changed_files_cap: if changed_total > 0 {
                EXTERNAL_CHANGED_FILES_CAP
            } else {
                0
            },
            changed_files_truncated: changed_total > EXTERNAL_CHANGED_FILES_CAP,
            external_edit_epoch: record.epoch,
        }
    }

    /// Insert or refresh the files a successful `act` touched, from CURRENT disk (PR-16) — the
    /// post-apply absorb.
    ///
    /// Hash each touched path through the admitted root and store the new baseline (creating the
    /// workspace record when needed). Deleted paths and move sources are baselined as `"<absent>"`, so
    /// the act's own removal is clean while a later external recreation is still detected. Leave every
    /// OTHER baseline entry untouched, so a genuine external edit to a tracked file the act did NOT
    /// touch STAYS detected. Does NOT bump the `epoch`; a no-op when `touched` is empty.
    ///
    /// Partial-progress fail-closed: an unreadable path never aborts the loop before later touched
    /// paths are baselined. Readable files receive their true SHA-256 hash; any unreadable path is
    /// recorded with the unknown-baseline sentinel (`"<unreadable>"`) so status stays dirty until a
    /// clean baseline is later recorded, and a combined error naming every unreadable path is
    /// returned once all paths have been processed.
    #[doc(hidden)]
    pub fn refresh_read_set(
        &self,
        workspace: &WorkspaceFs,
        touched: &BTreeSet<String>,
    ) -> anyhow::Result<()> {
        const UNKNOWN_BASELINE_SENTINEL: &str = "<unreadable>";
        if touched.is_empty() {
            return Ok(());
        }
        let key = workspace.identity();
        let mut external = self
            .external
            .lock()
            .expect("edit-session external-set mutex poisoned");
        let record = external.entry(key).or_default();
        let mut errors = Vec::new();
        for rel in touched {
            match hash_workspace_file(workspace, Path::new(rel)) {
                Ok(hash) => {
                    record.baseline.insert(rel.clone(), hash);
                    record.observed_drift.remove(rel);
                }
                Err(error) => {
                    record
                        .baseline
                        .insert(rel.clone(), UNKNOWN_BASELINE_SENTINEL.to_string());
                    record.observed_drift.remove(rel);
                    errors.push(format!("{rel}: {error}"));
                }
            }
        }
        if !errors.is_empty() {
            anyhow::bail!(
                "failed to hash {} touched file(s): {}",
                errors.len(),
                errors.join("; ")
            );
        }
        Ok(())
    }
}

/// SHA-256 (lowercase hex) of a workspace file's CURRENT disk content, or the sentinel `"<absent>"`
/// when it cannot be read — so a file appearing or disappearing between simulate and act is itself
/// detectable drift.
///
/// `pub(crate)` so the [`crate::edit_sessions::EditSessionRegistry`] out-of-band detection (PR-16)
/// re-uses the SAME hasher (never a second hand-rolled one), guaranteeing its baseline/current
/// comparison is byte-for-byte consistent with the plan-token read-set hashing.
#[doc(hidden)]
pub fn hash_workspace_file(workspace: &WorkspaceFs, path: &Path) -> anyhow::Result<String> {
    let relative = WorkspaceRel::from_path(path)?;
    if workspace.stat_optional(&relative)?.is_none() {
        return Ok("<absent>".to_string());
    }
    let file = workspace.open_file(&relative)?;
    anyhow::ensure!(
        file.identity().size() <= MAX_HASH_BYTES as u64,
        "file exceeds hash bound"
    );
    let mut offset = 0u64;
    let mut hasher = Sha256::new();
    while offset < file.identity().size() {
        let remaining = (file.identity().size() - offset).min(MAX_READ_BYTES as u64) as usize;
        let read = file.read_range_bounded(offset, remaining)?;
        anyhow::ensure!(
            !read.bytes().is_empty(),
            "file ended before its admitted identity"
        );
        hasher.update(read.bytes());
        offset += read.bytes().len() as u64;
    }
    Ok(hex(&hasher.finalize()))
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn hash_file(path: &Path) -> String {
    std::fs::read(path).map_or_else(
        |_| "<absent>".to_string(),
        |bytes| hex(&Sha256::digest(bytes)),
    )
}

/// Lowercase hex of a byte slice (no `hex` crate dep — §change-3).
pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

// rmc-boundary: test-tooling
#[cfg(test)]
#[path = "../tests/edit_sessions_external_tests.rs"]
mod tests;
