//! Host-selected source of the unit inputs every graph build plans from (P11-D9, P11-D13).
//!
//! Parsed once at process start; no request parameter selects it. Explicit inputs
//! are the default: a captured file (or `<dir>/<workspace_layout_key>.json`) read at each build, recaptured
//! process-free for content edits; a file serves only the workspace label it was captured for (P11-D19). Cargo discovery is the labeled opt-in legacy mode. No input and no choice is a named setup
//! result, never a silent Cargo run.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use rmc_graph_build::static_plan::{StaticPlanError, StaticPlanRefusal};
use rmc_graph_build::unit_inputs::{SourceGone, SourceOwnership};
use rmc_graph_build::unit_walk::{
    PlanSidecar, PublishOutcome, PublishPrecondition, RefreshOutcome,
    publish_unit_input_pair_checked, refresh_workspace_sources_with_scope,
    workspace_body_edit_only,
};
pub use rmc_graph_build::unit_walk::{backup_path_for, lock_path_for, pending_sidecar_path_for};
use rmc_graph_build::{BuildOptions, InputsChanged, UnitInputSet, UnitPlanSource};
use rmc_graph_model::RustEdition;
use rmc_graph_store::{ExplicitInputFile, PlanningMode, WorkspaceEditLease};
use rmc_indexing::indexing::{EditionSource, SuppliedEditions};
use rmc_workspace_fs::{
    ArtifactFs, ArtifactRoot, ErrorCode, MAX_READ_BYTES, WorkspaceFs, read_absolute_file_optional,
};
use sha2::{Digest, Sha256};

use crate::capture_cache::{CaptureFileCache, ParsedCaptureFile, stat_absolute_file_optional};
use crate::static_plan_bridge::{
    ReducedCoverage, SidecarValidation, has_workspace_manifest, host_scope_for_workspace,
    is_sidecar_integrity_error, opt_in_capture_guard_reason, plan_static_for_workspace,
    run_before_publish_hook, static_plan_disabled, validate_sidecar_for_inputs_checked,
};

/// Unified freshness verdict for a published snapshot relative to the configured
/// [`BuildInputPolicy`] and its plan sidecar on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotInputState {
    /// Selected capture matches this workspace and the published snapshot (or policy is
    /// `LegacyCargo` / `Fixed`), and any plan sidecar is absent (legacy) or matched and unchanged.
    Current,
    /// A valid capture file for this workspace exists on disk (with absent or matched+unchanged
    /// sidecar), but the published snapshot was built from an older capture (different raw file
    /// digest or different planning mode). An automatic background rebuild can refresh the
    /// snapshot without requiring a new `rmc-input-capture` run.
    Recaptured { expected_path: PathBuf },
    /// A witnessed Cargo plan input or effective static-planning setting drifted on a
    /// server-managed standard capture; the next read or `workspace(action="prepare")` will
    /// re-plan statically without requiring manual `rmc-input-capture`.
    PlanDrift { reason: String },
    /// Capture file is missing/invalid/mismatched, its plan sidecar is invalid (fail closed), or
    /// manual capture is required (external file, opt-in host/std capture, or kill switch).
    NeedsSetup(SetupRequired),
}

/// True only when `expected` lies inside `<artifact_root>/unit-inputs/` with regular (non-symlink)
/// directories along the path and a regular (non-symlink) target file if present. Allows
/// `<artifact_root>/unit-inputs/` itself to be absent on cold start when `expected` is
/// `<artifact_root>/unit-inputs/<single normal filename>`.
///
/// Externally supplied `--unit-inputs <file>` paths outside `<artifact_root>/unit-inputs/` are
/// strictly read-only to the server so it never mutates user-managed files in place.
pub fn is_server_managed_capture(expected: &Path, artifact_root: &Path) -> bool {
    if !expected.is_absolute()
        || expected
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || !matches!(
            expected.components().next_back(),
            Some(Component::Normal(_))
        )
    {
        return false;
    }
    let Some(parent) = expected.parent() else {
        return false;
    };
    if !std::fs::symlink_metadata(artifact_root).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let Ok(canon_art) = std::fs::canonicalize(artifact_root) else {
        return false;
    };
    let managed_dir = artifact_root.join(DEFAULT_UNIT_INPUTS_DIR);
    match std::fs::symlink_metadata(&managed_dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return parent.file_name() == Some(OsStr::new(DEFAULT_UNIT_INPUTS_DIR))
                && parent.parent().is_some_and(|gp| {
                    std::fs::symlink_metadata(gp).is_ok_and(|meta| meta.is_dir())
                        && std::fs::canonicalize(gp).ok() == Some(canon_art)
                });
        }
        Ok(meta) if meta.is_dir() => {}
        _ => return false,
    }
    if !std::fs::symlink_metadata(parent).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let (Ok(canon_managed), Ok(canon_parent)) = (
        std::fs::canonicalize(&managed_dir),
        std::fs::canonicalize(parent),
    ) else {
        return false;
    };
    let Ok(rel_parent) = canon_parent.strip_prefix(&canon_managed) else {
        return false;
    };
    let mut cursor = managed_dir;
    for component in rel_parent.components() {
        let Component::Normal(name) = component else {
            return false;
        };
        cursor.push(name);
        if !std::fs::symlink_metadata(&cursor).is_ok_and(|meta| meta.is_dir()) {
            return false;
        }
    }
    match std::fs::symlink_metadata(expected) {
        Ok(meta) => meta.is_file(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Writer-lease discipline when [`BuildInputPolicy`] persists a process-free source refresh.
pub enum RefreshLease<'a> {
    /// Caller already holds the process-shared writer lease for `(workspace, artifact_root)`.
    /// Validated with `require_context` and reused without re-acquiring (preventing non-reentrant
    /// `WorkspaceSessionBusy`).
    Held {
        artifact_root: &'a ArtifactFs,
        lease: &'a WorkspaceEditLease,
    },
    /// Caller does not hold the writer lease; acquire a temporary `WorkspaceEditLease` on demand
    /// only when persisting refreshed unit inputs.
    Acquire(&'a ArtifactFs),
    /// Strictly read-only resolution: never run source refresh or write unit-input files.
    ReadOnly,
}

/// Outcome of attempting a single process-free source refresh after a native build returned
/// `InputsChanged::SourceNotSupplied` or `InputsChanged::ProbeNotDeclared`.
pub enum RefreshRetry {
    /// Refresh succeeded and persisted `<hash>.json.prev`, `<hash>.json`, and `<hash>.plan.json`
    /// atomically under the writer lease; retry the build once with these options.
    Refreshed(BuildOptions),
    /// Automatic refresh could not proceed (Cargo plan input changed, sidecar error, or write fault).
    SetupRequired(SetupRequired),
    /// Not applicable (non-`UnitInputs` policy, read-only lease, or legacy capture without a
    /// `.plan.json` sidecar); preserve the original typed `InputsChanged` error.
    NotApplicable,
}

/// Environment variable selecting an explicit captured unit-inputs file or directory.
pub const UNIT_INPUTS_ENV: &str = "RMC_UNIT_INPUTS";
/// Environment variable opting into the legacy Cargo discovery planner (`1`).
pub const LEGACY_CARGO_ENV: &str = "RMC_LEGACY_CARGO";
/// Default directory of captured inputs under the artifact root.
pub const DEFAULT_UNIT_INPUTS_DIR: &str = "unit-inputs";
/// External capture binary name referenced in unit-input setup guidance.
pub const CAPTURE_COMMAND: &str = "rmc-input-capture";

/// Host-selected source of unit inputs for graph builds (immutable after startup).
#[derive(Debug, Clone)]
pub enum BuildInputPolicy {
    /// Legacy Cargo planner (runs Cargo and rustc), chosen by `--legacy-cargo` / `RMC_LEGACY_CARGO=1`.
    LegacyCargo,
    /// Explicit inputs from a file, or from `<dir>/<workspace_layout_key>.json` when the path is a directory;
    /// `None` is `<artifact-root>/unit-inputs/`. A file serves only the workspace label it was captured for.
    UnitInputs(Option<PathBuf>),
    /// Programmatic harness seam (`RuntimeState::standalone_with_build_options`): exactly these options, no file.
    Fixed(Box<BuildOptions>),
}

impl Default for BuildInputPolicy {
    fn default() -> Self {
        Self::UnitInputs(None)
    }
}

/// Classification of why explicit unit inputs could not be admitted for a graph build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupReason {
    /// No input file exists at the expected path.
    MissingInputs,
    /// The file cannot be read (I/O fault, limit, symbolic link), parsed or validated, belongs to another workspace,
    /// or a listed source cannot be re-read: a new capture is not the cure for a fault of the host.
    InvalidInputs(String),
    /// A listed source is gone or a declared discovery probe changed: only a new capture can say more.
    SourcesChanged(String),
    /// The configured file holds a new capture that the current snapshot was not built from: no capture is needed,
    /// `build_hypergraph` rebuilds the snapshot from the file.
    InputsRecaptured(String),
}

impl SetupReason {
    /// The reason a typed [`InputsChanged`] stands for: a new capture for an undeclared path, a rebuild for a recapture.
    pub fn of_change(change: &InputsChanged) -> Self {
        match change {
            InputsChanged::SourceNotSupplied { path }
            | InputsChanged::ProbeNotDeclared { path } => Self::SourcesChanged(format!(
                "the path {path} is not declared by the unit inputs (a new file without a declared probe)"
            )),
            InputsChanged::InputFileRecaptured { path } => Self::InputsRecaptured(format!(
                "the unit input file {} holds a new capture",
                path.display()
            )),
        }
    }

    pub const fn code(&self) -> &'static str {
        match self {
            Self::MissingInputs => "missing_inputs",
            Self::InvalidInputs(_) => "invalid_inputs",
            Self::SourcesChanged(_) => "sources_changed",
            Self::InputsRecaptured(_) => "inputs_recaptured",
        }
    }
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::MissingInputs => None,
            Self::InvalidInputs(detail)
            | Self::SourcesChanged(detail)
            | Self::InputsRecaptured(detail) => Some(detail),
        }
    }
    /// The action the caller runs next: the host capture command, or `workspace(action="prepare")` after a recapture.
    pub const fn next_step(&self) -> &'static str {
        match self {
            Self::InputsRecaptured(_) => "workspace_prepare",
            _ => "capture_unit_inputs",
        }
    }

    /// The Cargo plan trigger or sidecar reason that prevented automatic process-free source
    /// refresh, if this refusal came from `NeedsPlan`.
    pub fn plan_trigger(&self) -> Option<&str> {
        let Self::SourcesChanged(detail) = self else {
            return None;
        };
        if detail.starts_with("plan input ")
            || detail.starts_with("plan target file ")
            || detail.starts_with("plan directory ")
            || detail.starts_with("host Cargo config ")
            || detail.starts_with("plan sidecar ")
            || detail.starts_with("unsupported plan sidecar ")
            || detail.starts_with("pending plan sidecar ")
            || detail.starts_with("unsupported pending plan sidecar ")
            || detail.starts_with("plan depends on ")
            || detail.starts_with("static plan refused:")
            || detail.starts_with("effective planning settings ")
            || detail.starts_with("effective settings check failed:")
            || detail.starts_with("existing capture contains opt-in stdlib units")
            || detail == "no plan side file"
            || detail.starts_with("unit root source is missing: ")
            || (detail.starts_with("unit ")
                && (detail.contains("contains captured host expansions")
                    || detail.contains("changed stdlib crate attributes")))
        {
            return Some(detail.as_str());
        }
        if detail.ends_with(" (no plan side file)") {
            return Some("no plan side file");
        }
        None
    }
}

/// The build needs unit inputs that the policy cannot supply; the capture command writes them. A typed error so
/// every layer can turn it into the `RequiresSetup` readiness result instead of a transport error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupRequired {
    pub workspace: PathBuf,
    pub expected_path: PathBuf,
    pub reason: SetupReason,
}

impl SetupRequired {
    pub fn capture_command(&self) -> String {
        format!(
            "{CAPTURE_COMMAND} --workspace {} --output {}",
            shell_word(&self.workspace),
            shell_word(&self.expected_path)
        )
    }
}

impl std::fmt::Display for SetupRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "unit inputs are required for workspace {} at {} ({}",
            self.workspace.display(),
            self.expected_path.display(),
            self.reason.code()
        )?;
        if let Some(detail) = self.reason.detail() {
            write!(f, ": {detail}")?;
        }
        match self.reason {
            SetupReason::InputsRecaptured(_) => write!(
                f,
                "); call workspace(action=\"prepare\") to rebuild the snapshot from the recaptured file"
            ),
            _ => write!(f, "); run `{}`", self.capture_command()),
        }
    }
}

impl std::error::Error for SetupRequired {}

/// A unit-input file captured by an older capture bridge than the one this server links
/// (`rmc_graph_build::unit_inputs::CURRENT_CAPTURE_BRIDGE`). The build still uses it: an older capture proves less,
/// never more (before bridge v6 it proves no derive helper, so more declarations stay gaps). The note tells the user
/// to capture the file again; it never refuses the build.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StaleCapture {
    pub file: PathBuf,
    pub captured_bridge: String,
    pub current_bridge: &'static str,
    pub recapture_command: String,
}

impl StaleCapture {
    /// The note for `file`, captured with `captured_bridge` for `workspace`, or `None` when the bridge is current.
    pub fn check(captured_bridge: &str, workspace: &Path, file: &Path) -> Option<Self> {
        let current = rmc_graph_build::unit_inputs::CURRENT_CAPTURE_BRIDGE;
        (captured_bridge != current).then(|| Self {
            file: file.to_path_buf(),
            captured_bridge: captured_bridge.to_owned(),
            current_bridge: current,
            recapture_command: format!(
                "{CAPTURE_COMMAND} --workspace {} --output {}",
                shell_word(workspace),
                shell_word(file)
            ),
        })
    }

    /// The note of the explicit inputs a snapshot was built from, or `None` for a legacy Cargo snapshot, a current
    /// capture, or a manifest that names no producer.
    pub fn of_snapshot(manifest: &rmc_graph_store::GraphManifest) -> Option<Self> {
        let catalog = manifest.explicit_inputs.as_ref()?;
        let bridge = catalog
            .unit_inputs
            .get("producer")?
            .get("bridge")?
            .as_str()?;
        let workspace = Path::new(&manifest.workspace_root);
        let file = match &catalog.selected_input_file {
            Some(selected) if selected.absolute => selected.path.clone(),
            Some(selected) => workspace.join(&selected.path),
            None => workspace.join("<the configured unit-input file>"),
        };
        Self::check(bridge, workspace, &file)
    }

    pub fn message(&self) -> String {
        format!(
            "the unit-input file {} was captured with bridge {}, and this server uses bridge {}; the build uses it, but \
             an older capture proves less (for example no derive helpers before v6), so more declarations stay gaps; \
             capture it again with `{}` and then call workspace(action=\"prepare\")",
            self.file.display(),
            self.captured_bridge,
            self.current_bridge,
            self.recapture_command
        )
    }
}

fn shell_word(path: &Path) -> String {
    let text = path.display().to_string();
    if !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./-:@%+=,".contains(&byte))
    {
        text
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// An absolute, lexically normalized spelling of a configured path (`.` and `..` folded; no symlink resolution, so
/// `link/..` names the parent of the link itself, not of its target). A symbolic link on the path is refused at read time.
fn absolute_normalized(path: &Path) -> Result<PathBuf, String> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| {
                format!(
                    "cannot resolve relative unit input path {}: {error}",
                    path.display()
                )
            })?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Ok(normalized)
}

/// A configured file, or `<dir>/<workspace-key>.json` when the location is a directory (`None`: the default
/// directory under the artifact root). The key is the graph store's per-workspace layout key (P11-D19), a digest of
/// the root identity and not of the label, so two labels of one root name one file; but a file serves only the label
/// it was captured for ([`workspace_mismatch`]), and the other label gets `InvalidInputs`. A missing location is a file
/// only when it ends in `.json` (any case); an existing one is what it is.
fn input_path(location: Option<&Path>, workspace: &WorkspaceFs, artifact_root: &Path) -> PathBuf {
    let location = location.map_or_else(
        || artifact_root.join(DEFAULT_UNIT_INPUTS_DIR),
        Path::to_path_buf,
    );
    let is_directory = match std::fs::metadata(&location) {
        Ok(metadata) => metadata.is_dir(),
        Err(_) => !location
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("json")),
    };
    if is_directory {
        location.join(workspace_file_name(workspace))
    } else {
        location
    }
}

/// `<workspace-key>.json`, the file a directory of captured inputs holds for `workspace`.
fn workspace_file_name(workspace: &WorkspaceFs) -> String {
    format!(
        "{}.json",
        rmc_graph_store::workspace_layout_key(workspace.identity())
    )
}

/// The named message of a failed read of the configured input file.
fn read_failure(path: &Path, error: &rmc_workspace_fs::Error) -> String {
    match error.code() {
        ErrorCode::PathSymlink | ErrorCode::RootSymlink => format!(
            "the unit input file {} is, or lies under, a symbolic link; the server reads it without following links, so configure the real path",
            path.display()
        ),
        _ => format!("read unit input file: {error}"),
    }
}

impl BuildInputPolicy {
    /// A flag wins over the environment variable of either mode: `--legacy-cargo` over an exported `RMC_UNIT_INPUTS`,
    /// and `--unit-inputs` over an exported `RMC_LEGACY_CARGO=1`. Two choices from the same kind of source (both flags, or
    /// both variables) conflict and are a usage error. The variables are read only when no flag is given, so a flag is
    /// never refused for an unsupported variable value it overrides.
    pub fn from_sources(
        flag_unit_inputs: Option<PathBuf>,
        flag_legacy: bool,
        env: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let (legacy, path) = if flag_legacy || flag_unit_inputs.is_some() {
            (flag_legacy, flag_unit_inputs)
        } else {
            let env_legacy = match env(LEGACY_CARGO_ENV)
                .as_deref()
                .and_then(|value| value.to_str())
            {
                None | Some("") | Some("0") => false,
                Some("1") => true,
                Some(other) => {
                    return Err(format!(
                        "unsupported {LEGACY_CARGO_ENV} value `{other}`; expected 1 to choose the legacy Cargo planner"
                    ));
                }
            };
            (
                env_legacy,
                env(UNIT_INPUTS_ENV)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from),
            )
        };
        match (legacy, path) {
            (true, Some(_)) => Err(format!(
                "--legacy-cargo ({LEGACY_CARGO_ENV}=1) and --unit-inputs ({UNIT_INPUTS_ENV}) are mutually exclusive"
            )),
            (true, None) => Ok(Self::LegacyCargo),
            (false, Some(path)) => Ok(Self::UnitInputs(Some(absolute_normalized(&path)?))),
            (false, None) => Ok(Self::UnitInputs(None)),
        }
    }

    pub fn from_host_env(
        flag_unit_inputs: Option<PathBuf>,
        flag_legacy: bool,
    ) -> Result<Self, String> {
        Self::from_sources(flag_unit_inputs, flag_legacy, |name| std::env::var_os(name))
    }

    pub fn fixed(options: BuildOptions) -> Self {
        Self::Fixed(Box::new(options))
    }

    /// The file this policy reads for `workspace`, or `None` when it reads none.
    pub fn expected_path(&self, workspace: &WorkspaceFs, artifact_root: &Path) -> Option<PathBuf> {
        let Self::UnitInputs(location) = self else {
            return None;
        };
        Some(input_path(location.as_deref(), workspace, artifact_root))
    }

    /// Where syntax-only indexing gets editions for `workspace` (P11-D14). Only the labeled legacy Cargo mode is
    /// `CargoMetadata`, the one mode that runs a process here. Explicit mode reads editions from the input set: the
    /// configured file (parsed only, no source re-hash) when it is usable and was captured for this workspace (the
    /// label check of [`Self::resolve`]), else the explicit catalog of the current snapshot; with neither it is
    /// `None`, which parses under the default edition and never asks Cargo. Request readiness, index tools and
    /// background sync share this one rule, so their index markers agree. Blocking file read in explicit mode; async
    /// callers use [`Self::edition_source_async`].
    pub fn edition_source(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &ArtifactFs,
        snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    ) -> EditionSource {
        let location = match self {
            Self::LegacyCargo => return EditionSource::CargoMetadata,
            Self::Fixed(options) => {
                return match &options.plan_source {
                    UnitPlanSource::LegacyCargo => EditionSource::CargoMetadata,
                    UnitPlanSource::Explicit(inputs) => {
                        EditionSource::Supplied(supplied_editions(inputs))
                    }
                    UnitPlanSource::Unconfigured => EditionSource::None,
                };
            }
            Self::UnitInputs(location) => location,
        };
        explicit_editions(
            file_editions(
                location.as_deref(),
                workspace,
                artifact_root.admitted_label(),
            ),
            snapshot,
        )
    }

    /// [`Self::edition_source`] with the input file read and parsed on the blocking pool.
    pub async fn edition_source_async(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &ArtifactFs,
        snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    ) -> EditionSource {
        let Self::UnitInputs(location) = self else {
            return self.edition_source(workspace, artifact_root, snapshot);
        };
        let (location, handle, root) = (
            location.clone(),
            workspace.clone(),
            artifact_root.admitted_label().to_path_buf(),
        );
        let from_file = match tokio::task::spawn_blocking(move || {
            file_editions(location.as_deref(), &handle, &root)
        })
        .await
        {
            Ok(editions) => editions,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            // Only a runtime shutdown cancels the task: the file is unusable for this call and the catalog answers.
            Err(_) => None,
        };
        explicit_editions(from_file, snapshot)
    }

    /// The setup result for `workspace` when this policy has no usable input file.
    pub fn setup_required(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &Path,
        reason: SetupReason,
    ) -> SetupRequired {
        SetupRequired {
            workspace: workspace.admitted_label().to_path_buf(),
            expected_path: match self {
                Self::UnitInputs(location) => {
                    input_path(location.as_deref(), workspace, artifact_root)
                }
                _ => input_path(None, workspace, artifact_root),
            },
            reason,
        }
    }

    /// Evaluate whether a published snapshot (`manifest`) is current relative to this policy's
    /// selected capture file and plan sidecar on disk.
    pub fn evaluate_snapshot_input_state(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &Path,
        manifest: &rmc_graph_store::GraphManifest,
    ) -> SnapshotInputState {
        self.evaluate_snapshot_input_state_with_coverage(workspace, artifact_root, manifest)
            .0
    }

    /// Read-only snapshot freshness verdict plus any reduced static-plan coverage metadata
    /// recorded on the active `PlanSidecar`. Never writes disk.
    pub fn evaluate_snapshot_input_state_with_coverage(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &Path,
        manifest: &rmc_graph_store::GraphManifest,
    ) -> (SnapshotInputState, Option<ReducedCoverage>) {
        let Self::UnitInputs(location) = self else {
            return (SnapshotInputState::Current, None);
        };
        let expected = input_path(location.as_deref(), workspace, artifact_root);
        let setup = |reason| SetupRequired {
            workspace: workspace.admitted_label().to_path_buf(),
            expected_path: expected.clone(),
            reason,
        };
        let loaded = match load_capture_file(&expected, workspace, &setup) {
            Ok(Some(loaded)) => loaded,
            Ok(None) if manifest.planning_mode == PlanningMode::LegacyCargo => {
                return (SnapshotInputState::Current, None);
            }
            Ok(None) => {
                return (
                    SnapshotInputState::NeedsSetup(setup(SetupReason::MissingInputs)),
                    None,
                );
            }
            Err(err) => return (SnapshotInputState::NeedsSetup(err), None),
        };
        let reduced_coverage = match validate_sidecar_for_inputs_checked(
            &expected,
            &loaded.inputs,
            loaded.canonical_digest,
            workspace,
            &setup,
        ) {
            SidecarValidation::FailClosed(err) => {
                return (SnapshotInputState::NeedsSetup(err), None);
            }
            SidecarValidation::Drift { reason, .. } => {
                if !static_plan_disabled()
                    && is_server_managed_capture(&expected, artifact_root)
                    && opt_in_capture_guard_reason(&loaded.inputs).is_none()
                    && has_workspace_manifest(workspace)
                {
                    return (SnapshotInputState::PlanDrift { reason }, None);
                }
                let detail = opt_in_capture_guard_reason(&loaded.inputs).unwrap_or(reason);
                return (
                    SnapshotInputState::NeedsSetup(setup(SetupReason::SourcesChanged(detail))),
                    None,
                );
            }
            SidecarValidation::Current { sidecar, .. } => ReducedCoverage::from_sidecar(&sidecar),
            SidecarValidation::Absent => None,
        };
        let matches_manifest = manifest.planning_mode == PlanningMode::ExplicitInputs
            && manifest.explicit_inputs.as_ref().is_some_and(|catalog| {
                catalog.selected_input_file.as_ref().map_or_else(
                    || manifest.unit_input_digest == hex_digest_32(&loaded.canonical_digest),
                    |recorded| recorded.content_hash == loaded.raw_digest,
                )
            });
        let state = if matches_manifest {
            SnapshotInputState::Current
        } else {
            SnapshotInputState::Recaptured {
                expected_path: expected,
            }
        };
        (state, reduced_coverage)
    }

    /// Build options for `workspace` straight from the policy; needs no prior build. Explicit mode reads the file
    /// once, re-hashes each distinct listed workspace source once, process-free (content edits are silent), and witnesses
    /// the file by absolute path and content digest. When a structural module change or discovery/completeness-altering
    /// content edit occurs on a server-managed capture with a matching `.plan.json` sidecar, runs process-free workspace
    /// source refresh and atomically publishes `<hash>.json.prev`, `<hash>.json`, and `<hash>.plan.json` via Frontend's
    /// single-commit-point helper under `WorkspaceEditLease` -> `<stem>.lock`. External `--unit-inputs` files outside
    /// `<artifact_root>/unit-inputs/` are strictly read-only. Cargo plan changes, invalid sidecars, and missing/unusable
    /// inputs fail closed with [`SetupRequired`]. Blocking file work: async callers use `RuntimeState::resolve_build_options`.
    pub fn resolve(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &Path,
    ) -> Result<BuildOptions, SetupRequired> {
        if let Ok(root) = ArtifactRoot::open(artifact_root) {
            let handle = root.handle();
            return self.resolve_with_lease(
                workspace,
                artifact_root,
                RefreshLease::Acquire(&handle),
            );
        }
        self.resolve_with_lease(workspace, artifact_root, RefreshLease::ReadOnly)
    }

    /// [`Self::resolve`] with explicit writer-lease discipline so callers that already hold
    /// [`WorkspaceEditLease`] never re-acquire it and strictly read-only callers never mutate disk.
    pub fn resolve_with_lease(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &Path,
        lease: RefreshLease<'_>,
    ) -> Result<BuildOptions, SetupRequired> {
        self.resolve_with_lease_inner(workspace, artifact_root, &lease, true)
    }

    fn resolve_with_lease_inner(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &Path,
        lease: &RefreshLease<'_>,
        allow_cas_retry: bool,
    ) -> Result<BuildOptions, SetupRequired> {
        let expected = match self {
            Self::LegacyCargo => return Ok(BuildOptions::legacy_cargo()),
            Self::Fixed(options) => return Ok((**options).clone()),
            Self::UnitInputs(location) => input_path(location.as_deref(), workspace, artifact_root),
        };
        let ctx = ResolveCtx {
            policy: self,
            expected: &expected,
            workspace,
            artifact_root,
            lease,
            allow_cas_retry,
        };
        let Some(loaded) = load_capture_file(&expected, workspace, &|r| ctx.setup(r))? else {
            if !matches!(lease, RefreshLease::ReadOnly)
                && !static_plan_disabled()
                && is_server_managed_capture(&expected, artifact_root)
                && has_workspace_manifest(workspace)
            {
                return ctx.plan_and_publish_static(PublishPrecondition::ExpectAbsent, false);
            }
            return Err(ctx.setup(SetupReason::MissingInputs));
        };
        let (matched_sidecar, sidecar_digest) = match validate_sidecar_for_inputs_checked(
            &expected,
            &loaded.inputs,
            loaded.canonical_digest,
            workspace,
            &|r| ctx.setup(r),
        ) {
            SidecarValidation::FailClosed(err) => return Err(err),
            SidecarValidation::Drift { reason, raw_digest } => {
                return ctx.warm_replan(&loaded, raw_digest, reason);
            }
            SidecarValidation::Current {
                sidecar,
                raw_digest,
            } => (Some(sidecar), Some(raw_digest)),
            SidecarValidation::Absent => (None, None),
        };
        let structural_trigger = match loaded.inputs.recapture_workspace_sources(workspace) {
            Ok(recaptured) => match structural_change(&loaded.inputs, &recaptured) {
                None => {
                    if let Some(sidecar) = matched_sidecar.as_ref()
                        && workspace_sources_changed(&loaded.inputs, &recaptured)
                    {
                        let pure_body_edit = sidecar.external_plan_inputs_unwitnessed
                            && opt_in_capture_guard_reason(&loaded.inputs).is_none()
                            && workspace_body_edit_only(&recaptured, sidecar, workspace).map_err(
                                |err| {
                                    ctx.setup(SetupReason::InvalidInputs(format!(
                                        "check workspace sources: {err:#}"
                                    )))
                                },
                            )?;
                        if !pure_body_edit
                            && let Some(refreshed) = ctx.option_a_or_replan(
                                &loaded,
                                Some(sidecar),
                                sidecar_digest,
                                "workspace source edits changed module discovery or completeness",
                                Some(&recaptured),
                            )?
                        {
                            return Ok(refreshed);
                        }
                    }
                    return Ok(BuildOptions {
                        input_file_witness: Some(ExplicitInputFile::at_absolute_path(
                            expected,
                            loaded.raw_digest,
                        )),
                        ..BuildOptions::explicit(recaptured)
                    });
                }
                Some(change) => change,
            },
            Err(err) => match err.downcast_ref::<SourceGone>() {
                Some(gone) => format!("{gone}"),
                None => {
                    return Err(ctx.setup(SetupReason::InvalidInputs(format!(
                        "re-read the workspace sources: {err:#}"
                    ))));
                }
            },
        };
        if matches!(lease, RefreshLease::ReadOnly) {
            return Err(ctx.setup(SetupReason::SourcesChanged(structural_trigger)));
        }
        ctx.option_a_or_replan(
            &loaded,
            matched_sidecar.as_ref(),
            sidecar_digest,
            &structural_trigger,
            None,
        )?
        .ok_or_else(|| ctx.setup(SetupReason::SourcesChanged(structural_trigger)))
    }

    /// Entry point B: attempt a single process-free source refresh when the native graph build
    /// discovered an undeclared module file (`InputsChanged::SourceNotSupplied` or
    /// `InputsChanged::ProbeNotDeclared`).
    pub fn refresh_after_inputs_changed(
        &self,
        workspace: &WorkspaceFs,
        artifact_root: &Path,
        lease: RefreshLease<'_>,
        base_options: &BuildOptions,
        change: &InputsChanged,
    ) -> RefreshRetry {
        if !matches!(
            change,
            InputsChanged::SourceNotSupplied { .. } | InputsChanged::ProbeNotDeclared { .. }
        ) || matches!(lease, RefreshLease::ReadOnly)
            || !matches!(base_options.plan_source, UnitPlanSource::Explicit(_))
        {
            return RefreshRetry::NotApplicable;
        }
        let Self::UnitInputs(location) = self else {
            return RefreshRetry::NotApplicable;
        };
        let expected = input_path(location.as_deref(), workspace, artifact_root);
        let ctx = ResolveCtx {
            policy: self,
            expected: &expected,
            workspace,
            artifact_root,
            lease: &lease,
            allow_cas_retry: true,
        };
        let loaded = match load_capture_file(&expected, workspace, &|r| ctx.setup(r)) {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return RefreshRetry::SetupRequired(ctx.setup(SetupReason::MissingInputs)),
            Err(err) => return RefreshRetry::SetupRequired(err),
        };
        let finish = |res: Result<BuildOptions, SetupRequired>| match res {
            Ok(opts) => RefreshRetry::Refreshed(BuildOptions {
                input_file_witness: opts.input_file_witness,
                plan_source: opts.plan_source,
                ..base_options.clone()
            }),
            Err(err) => RefreshRetry::SetupRequired(err),
        };
        let (sidecar, sidecar_digest) = match validate_sidecar_for_inputs_checked(
            &expected,
            &loaded.inputs,
            loaded.canonical_digest,
            workspace,
            &|r| ctx.setup(r),
        ) {
            SidecarValidation::FailClosed(err) => return RefreshRetry::SetupRequired(err),
            SidecarValidation::Drift { reason, raw_digest } => {
                return finish(ctx.warm_replan(&loaded, raw_digest, reason));
            }
            SidecarValidation::Current {
                sidecar,
                raw_digest,
            } => (sidecar, Some(raw_digest)),
            SidecarValidation::Absent => {
                if !static_plan_disabled()
                    && is_server_managed_capture(&expected, artifact_root)
                    && opt_in_capture_guard_reason(&loaded.inputs).is_none()
                    && has_workspace_manifest(workspace)
                {
                    return finish(ctx.warm_replan(&loaded, None, "no plan side file".to_owned()));
                }
                return RefreshRetry::NotApplicable;
            }
        };
        let trigger = SetupReason::of_change(change);
        let trigger_text = trigger.detail().unwrap_or("workspace sources changed");
        finish(
            ctx.option_a_or_replan(&loaded, Some(&sidecar), sidecar_digest, trigger_text, None)
                .map(|opt| opt.expect("unfiltered Option A refresh returns options")),
        )
    }
}

type LoadedCapture = Arc<ParsedCaptureFile>;

fn load_capture_file_parsed<E>(
    expected: &Path,
    setup: &impl Fn(SetupReason) -> E,
) -> Result<Option<LoadedCapture>, E> {
    if let Some(stat_id) = stat_absolute_file_optional(expected)
        && let Some(cached) = CaptureFileCache::shared().get(expected, stat_id)
    {
        return Ok(Some(cached));
    }
    let observed_before_ns = crate::capture_cache::now_ns();
    let Some(read) = read_absolute_file_optional(expected, MAX_READ_BYTES)
        .map_err(|err| setup(SetupReason::InvalidInputs(read_failure(expected, &err))))?
    else {
        return Ok(None);
    };
    let raw_digest: [u8; 32] = Sha256::digest(read.bytes()).into();
    let inputs = UnitInputSet::from_json(read.bytes())
        .map_err(|err| setup(SetupReason::InvalidInputs(format!("{err:#}"))))?;
    let canonical_digest = inputs.digest().map_err(|err| {
        setup(SetupReason::InvalidInputs(format!(
            "compute unit input digest: {err:#}"
        )))
    })?;
    let parsed = Arc::new(ParsedCaptureFile {
        raw_digest,
        inputs,
        canonical_digest,
    });
    CaptureFileCache::shared().insert_at(
        expected,
        read.identity(),
        Arc::clone(&parsed),
        observed_before_ns,
    );
    Ok(Some(parsed))
}

fn load_capture_file(
    expected: &Path,
    workspace: &WorkspaceFs,
    setup: &impl Fn(SetupReason) -> SetupRequired,
) -> Result<Option<LoadedCapture>, SetupRequired> {
    let Some(parsed) = load_capture_file_parsed(expected, setup)? else {
        return Ok(None);
    };
    if let Some(mismatch) = workspace_mismatch(&parsed.inputs, workspace) {
        return Err(setup(SetupReason::InvalidInputs(mismatch)));
    }
    Ok(Some(parsed))
}

struct ResolveCtx<'a> {
    policy: &'a BuildInputPolicy,
    expected: &'a Path,
    workspace: &'a WorkspaceFs,
    artifact_root: &'a Path,
    lease: &'a RefreshLease<'a>,
    allow_cas_retry: bool,
}

impl ResolveCtx<'_> {
    fn setup(&self, reason: SetupReason) -> SetupRequired {
        SetupRequired {
            workspace: self.workspace.admitted_label().to_path_buf(),
            expected_path: self.expected.to_path_buf(),
            reason,
        }
    }

    fn option_a_or_replan(
        &self,
        loaded: &LoadedCapture,
        sidecar: Option<&PlanSidecar>,
        sidecar_digest: Option<[u8; 32]>,
        trigger: &str,
        only_if_differs_from: Option<&UnitInputSet>,
    ) -> Result<Option<BuildOptions>, SetupRequired> {
        let scope = host_scope_for_workspace(self.workspace);
        match refresh_workspace_sources_with_scope(&loaded.inputs, sidecar, self.workspace, &scope)
        {
            Ok(RefreshOutcome::Refreshed {
                unit_inputs,
                sidecar: updated_sidecar,
            }) => {
                if only_if_differs_from
                    .is_some_and(|recap| !workspace_unit_walk_differs(&unit_inputs, recap))
                {
                    return Ok(None);
                }
                if matches!(self.lease, RefreshLease::ReadOnly) {
                    return Err(self.setup(SetupReason::SourcesChanged(trigger.to_owned())));
                }
                if !is_server_managed_capture(self.expected, self.artifact_root) {
                    return Err(self.setup(SetupReason::SourcesChanged(
                        external_read_only_detail(self.expected, trigger),
                    )));
                }
                let new_bytes = serde_json::to_vec(&unit_inputs).map_err(|err| {
                    self.setup(SetupReason::InvalidInputs(format!(
                        "encode refreshed unit inputs: {err:#}"
                    )))
                })?;
                let sidecar_bytes = updated_sidecar.to_json_bytes().map_err(|err| {
                    self.setup(SetupReason::InvalidInputs(format!(
                        "encode refreshed sidecar: {err:#}"
                    )))
                })?;
                let expect_pair = PublishPrecondition::ExpectPair {
                    inputs_raw_digest: loaded.raw_digest,
                    sidecar_raw_digest: sidecar_digest,
                };
                self.publish_or_retry(&unit_inputs, &new_bytes, &sidecar_bytes, true, expect_pair)
                    .map(Some)
            }
            Ok(RefreshOutcome::NeedsPlan {
                reason,
                changed_path,
            }) => {
                let detail = if changed_path.is_some() || only_if_differs_from.is_some() {
                    reason
                } else {
                    format!("{trigger} ({reason})")
                };
                self.warm_replan(loaded, sidecar_digest, detail).map(Some)
            }
            Err(err) => Err(self.setup(SetupReason::InvalidInputs(format!(
                "refresh workspace sources: {err:#}"
            )))),
        }
    }

    fn warm_replan(
        &self,
        loaded: &LoadedCapture,
        sidecar_digest: Option<[u8; 32]>,
        reason: String,
    ) -> Result<BuildOptions, SetupRequired> {
        if matches!(self.lease, RefreshLease::ReadOnly)
            || is_sidecar_integrity_error(&reason)
            || static_plan_disabled()
            || !has_workspace_manifest(self.workspace)
        {
            return Err(self.setup(SetupReason::SourcesChanged(reason)));
        }
        if !is_server_managed_capture(self.expected, self.artifact_root) {
            return Err(
                self.setup(SetupReason::SourcesChanged(external_read_only_detail(
                    self.expected,
                    &reason,
                ))),
            );
        }
        if let Some(guard_reason) = opt_in_capture_guard_reason(&loaded.inputs) {
            return Err(self.setup(SetupReason::SourcesChanged(guard_reason)));
        }
        let precondition = PublishPrecondition::ExpectPair {
            inputs_raw_digest: loaded.raw_digest,
            sidecar_raw_digest: sidecar_digest,
        };
        self.plan_and_publish_static(precondition, true)
    }

    fn plan_and_publish_static(
        &self,
        precondition: PublishPrecondition,
        write_backup: bool,
    ) -> Result<BuildOptions, SetupRequired> {
        let out = match plan_static_for_workspace(self.workspace) {
            Ok(out) => out,
            Err(StaticPlanError::Refused(refusal)) => {
                let msg = format!("static plan refused: {refusal}");
                let reason = match refusal {
                    StaticPlanRefusal::BoundaryOrLimitExceeded { .. } => {
                        SetupReason::InvalidInputs(msg)
                    }
                    _ => SetupReason::SourcesChanged(msg),
                };
                return Err(self.setup(reason));
            }
            Err(StaticPlanError::Fault(err)) => {
                return Err(self.setup(SetupReason::InvalidInputs(format!(
                    "static plan failed: {err:#}"
                ))));
            }
        };
        self.publish_or_retry(
            &out.unit_inputs,
            &out.inputs_bytes,
            &out.sidecar_bytes,
            write_backup,
            precondition,
        )
    }

    fn publish_or_retry(
        &self,
        unit_inputs: &UnitInputSet,
        inputs_bytes: &[u8],
        sidecar_bytes: &[u8],
        write_backup: bool,
        precondition: PublishPrecondition,
    ) -> Result<BuildOptions, SetupRequired> {
        let new_digest = match self
            .publish_checked(inputs_bytes, sidecar_bytes, write_backup, precondition)
            .map_err(|err| {
                self.setup(SetupReason::InvalidInputs(format!(
                    "write refreshed unit inputs: {err:#}"
                )))
            })? {
            PublishOutcome::Published { raw_digest, .. } => raw_digest,
            PublishOutcome::PreconditionFailed { .. } => {
                return if self.allow_cas_retry {
                    self.policy.resolve_with_lease_inner(
                        self.workspace,
                        self.artifact_root,
                        self.lease,
                        false,
                    )
                } else {
                    Err(self.setup(SetupReason::InvalidInputs(
                        "concurrent unit input capture conflicted twice; retry".to_owned(),
                    )))
                };
            }
        };
        let normalized = unit_inputs
            .recapture_workspace_sources(self.workspace)
            .map_err(|err| {
                self.setup(SetupReason::InvalidInputs(format!(
                    "re-read refreshed workspace sources: {err:#}"
                )))
            })?;
        Ok(BuildOptions {
            input_file_witness: Some(ExplicitInputFile::at_absolute_path(
                self.expected.to_path_buf(),
                new_digest,
            )),
            ..BuildOptions::explicit(normalized)
        })
    }

    fn publish_checked(
        &self,
        inputs_bytes: &[u8],
        sidecar_bytes: &[u8],
        write_backup: bool,
        precondition: PublishPrecondition,
    ) -> anyhow::Result<PublishOutcome> {
        let _acquired_lease = match self.lease {
            RefreshLease::Held {
                artifact_root,
                lease,
            } => {
                lease.require_context(artifact_root, self.workspace)?;
                None
            }
            RefreshLease::Acquire(artifact_root) => {
                Some(WorkspaceEditLease::acquire(artifact_root, self.workspace)?)
            }
            RefreshLease::ReadOnly => {
                anyhow::bail!("cannot persist unit inputs under a read-only lease");
            }
        };
        run_before_publish_hook(self.workspace, self.expected);
        publish_unit_input_pair_checked(
            self.expected,
            inputs_bytes,
            sidecar_bytes,
            write_backup,
            precondition,
        )
        .context("publish unit input pair")
    }
}

pub(crate) fn format_sidecar_invalid(message: String) -> String {
    if message.starts_with("plan sidecar ")
        || message.starts_with("unsupported plan sidecar ")
        || message.starts_with("pending plan sidecar ")
        || message.starts_with("unsupported pending plan sidecar ")
    {
        message
    } else {
        format!("plan sidecar invalid: {message}")
    }
}

fn external_read_only_detail(expected: &Path, trigger: &str) -> String {
    format!(
        "{trigger}; configured unit input file {} is external/read-only — rerun {CAPTURE_COMMAND}",
        expected.display()
    )
}

fn workspace_sources_changed(before: &UnitInputSet, after: &UnitInputSet) -> bool {
    before.units.len() != after.units.len()
        || before
            .units
            .iter()
            .zip(&after.units)
            .any(|(lhs, rhs)| lhs.sources != rhs.sources || lhs.discovery != rhs.discovery)
}

fn workspace_unit_walk_differs(refreshed: &UnitInputSet, recaptured: &UnitInputSet) -> bool {
    refreshed.units.len() != recaptured.units.len()
        || refreshed
            .units
            .iter()
            .zip(&recaptured.units)
            .any(|(lhs, rhs)| {
                lhs.sources != rhs.sources
                    || lhs.discovery != rhs.discovery
                    || lhs.generated.completeness != rhs.generated.completeness
            })
}

fn hex_digest_32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Why `inputs` do not serve `workspace`, or `None` when they were captured for its label: a workspace-owned source
/// root with another label (captured for another workspace: one shared `--unit-inputs` file and several workspaces),
/// or no workspace-owned root at all (a hand-written or damaged file; the capture command always writes one).
fn workspace_mismatch(inputs: &UnitInputSet, workspace: &WorkspaceFs) -> Option<String> {
    rmc_graph_build::input_workspace_mismatch(inputs, workspace)
}

/// The editions of the configured input file of `workspace`, when the file exists, parses and was captured for this
/// workspace's label ([`workspace_mismatch`]); a file of another workspace, or one with no workspace root, never lends
/// its editions. Blocking file read.
fn file_editions(
    location: Option<&Path>,
    workspace: &WorkspaceFs,
    artifact_root: &Path,
) -> Option<SuppliedEditions> {
    let expected = input_path(location, workspace, artifact_root);
    let loaded = load_capture_file_parsed(&expected, &|_| ())
        .ok()
        .flatten()?;
    if workspace_mismatch(&loaded.inputs, workspace).is_some() {
        return None;
    }
    Some(supplied_editions(&loaded.inputs))
}

/// The file's editions, else those of the explicit catalog of `snapshot` (the workspace's own current snapshot), else none.
fn explicit_editions(
    from_file: Option<SuppliedEditions>,
    snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
) -> EditionSource {
    let from_catalog = || {
        snapshot
            .and_then(|snapshot| snapshot.manifest().explicit_inputs.as_ref())
            .and_then(|catalog| {
                serde_json::from_value::<UnitInputSet>(catalog.unit_inputs.clone()).ok()
            })
            .map(|inputs| supplied_editions(&inputs))
    };
    from_file
        .or_else(from_catalog)
        .map_or(EditionSource::None, EditionSource::Supplied)
}

/// The edition of every workspace-owned unit, by its workspace-relative crate root file.
fn supplied_editions(inputs: &UnitInputSet) -> SuppliedEditions {
    let workspace_roots = inputs
        .source_roots
        .iter()
        .filter(|root| root.ownership == SourceOwnership::Workspace)
        .map(|root| root.id.as_str())
        .collect::<Vec<_>>();
    SuppliedEditions::from_target_roots(
        inputs
            .units
            .iter()
            .filter(|unit| workspace_roots.contains(&unit.source_root.as_str()))
            .filter_map(|unit| {
                Some((
                    PathBuf::from(&unit.root),
                    RustEdition::parse(&unit.edition)?,
                ))
            }),
    )
}

/// The first declared discovery probe whose state changed on disk (a negative probe now present, a listed probe gone,
/// a directory listing changed). Content hashes of present files are not structural.
fn structural_change(before: &UnitInputSet, after: &UnitInputSet) -> Option<String> {
    rmc_graph_build::input_structure_change(before, after)
}

#[cfg(test)]
#[path = "../tests/build_inputs_tests.rs"]
mod tests;
