//! Process-free static planning bridge, kill switch, opt-in guards, and reduced-coverage diagnostics.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rmc_graph_build::UnitInputSet;
use rmc_graph_build::static_plan::config::{
    compute_effective_settings_digest_with_inputs, process_cargo_env,
};
use rmc_graph_build::static_plan::{
    StaticPlanError, StaticPlanOptions, StaticPlanOutput,
    compute_effective_settings_digest_for_inputs_with_probes_with_env,
    plan_and_walk_static_with_env,
};
use rmc_graph_build::unit_inputs::{BUILD_SCRIPT_RECORD, SourceOwnership};
use rmc_graph_build::unit_walk::{
    HostConfigScope, PlanCheckOutcome, PlanSidecar, SidecarState, check_plan_sidecar_with_settings,
    read_sidecar_for_inputs_with_digest,
};
use rmc_workspace_fs::{MAX_READ_BYTES, SourceRel, SourceRoot, WorkspaceFs, now_ns};
use sha2::{Digest, Sha256};

use crate::build_inputs::{SetupReason, SetupRequired, format_sidecar_invalid};
use crate::sidecar_cache::{SettingsKey, SidecarCacheKey, SidecarValidationCache};

/// Emergency kill switch: `1` or `true` (ASCII case-insensitive) disables static auto-planning.
pub const STATIC_PLAN_DISABLE_ENV: &str = "RMC_STATIC_PLAN_DISABLE";

const MAX_INLINE_COVERAGE_NAMES: usize = 20;

/// True when `RMC_STATIC_PLAN_DISABLE` is set to `1` or `true` (ASCII case-insensitive).
#[must_use]
pub fn static_plan_disabled() -> bool {
    std::env::var_os(STATIC_PLAN_DISABLE_ENV)
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// Reduced static-plan coverage recorded when `$CARGO_HOME/registry/src` lacked unpacked crates
/// or an opaque outside path dependency had no `Cargo.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ReducedCoverage {
    pub uncached_registry_derives: BTreeSet<String>,
    pub unproven_external_aliases: BTreeSet<String>,
    /// Absent outside path dependency manifest path -> declared package name.
    pub missing_outside_manifests: BTreeMap<String, String>,
}

impl ReducedCoverage {
    #[must_use]
    pub fn from_sidecar(sidecar: &PlanSidecar) -> Option<Self> {
        let coverage = Self {
            uncached_registry_derives: sidecar.uncached_registry_derives.clone(),
            unproven_external_aliases: sidecar.unproven_external_aliases.clone(),
            missing_outside_manifests: sidecar.missing_outside_manifests.clone(),
        };
        (!coverage.is_empty()).then_some(coverage)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.uncached_registry_derives.is_empty()
            && self.unproven_external_aliases.is_empty()
            && self.missing_outside_manifests.is_empty()
    }

    /// Honest diagnostic naming uncached derive crates, unverified external aliases, and absent
    /// outside path dependency manifests.
    #[must_use]
    pub fn diagnostic_message(&self) -> Option<String> {
        let mut parts = Vec::new();
        for (label, set) in [
            (
                "uncached registry derive crates",
                &self.uncached_registry_derives,
            ),
            (
                "unverified external crate aliases",
                &self.unproven_external_aliases,
            ),
        ] {
            if !set.is_empty() {
                parts.push(format!("{label} [{}]", format_name_list(set)));
            }
        }
        let registry = (!parts.is_empty()).then(|| {
            format!(
                "{} were absent from $CARGO_HOME; coverage auto-upgrades automatically once $CARGO_HOME is populated",
                parts.join(" and ")
            )
        });
        let manifests: BTreeSet<String> = self
            .missing_outside_manifests
            .iter()
            .map(|(path, name)| format!("{name} ({path})"))
            .collect();
        let missing = (!manifests.is_empty()).then(|| {
            format!(
                "outside path dependency manifests are absent: {}; their uses stay opaque external symbols, and coverage upgrades automatically when a manifest appears",
                format_name_list(&manifests)
            )
        });
        let sentences: Vec<String> = registry.into_iter().chain(missing).collect();
        (!sentences.is_empty())
            .then(|| format!("reduced static-plan coverage: {}", sentences.join("; ")))
    }
}

fn format_name_list(names: &BTreeSet<String>) -> String {
    let shown: Vec<&str> = names
        .iter()
        .take(MAX_INLINE_COVERAGE_NAMES)
        .map(String::as_str)
        .collect();
    if let Some(extra) = names.len().checked_sub(MAX_INLINE_COVERAGE_NAMES)
        && extra > 0
    {
        format!("{}, ... (+{extra} more)", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

pub(crate) enum SidecarValidation {
    Absent,
    Current {
        sidecar: PlanSidecar,
        raw_digest: [u8; 32],
    },
    Drift {
        reason: String,
        raw_digest: Option<[u8; 32]>,
    },
    FailClosed(SetupRequired),
}

/// Non-`None` when `inputs` carries opt-in host expansions/outputs or stdlib units.
pub(crate) fn opt_in_capture_guard_reason(inputs: &UnitInputSet) -> Option<String> {
    if inputs
        .source_roots
        .iter()
        .any(|root| root.ownership == SourceOwnership::Std)
    {
        return Some(
            "existing capture contains opt-in stdlib units; rerun rmc-input-capture --rust-src"
                .to_owned(),
        );
    }
    inputs.units.iter().find_map(|unit| {
        let has_host = !unit.generated.host_expansions.is_empty()
            || !unit.generated.host_outputs.is_empty()
            || !unit.generated.sources.is_empty()
            || unit.semantic_options.contains_key(BUILD_SCRIPT_RECORD);
        has_host.then(|| {
            format!(
                "unit {} contains captured host expansions or generated outputs; rerun rmc-input-capture --proc-macros --build-scripts",
                unit.id
            )
        })
    })
}

/// True for sidecar integrity/schema/security errors that must always fail closed.
pub(crate) fn is_sidecar_integrity_error(reason: &str) -> bool {
    reason.starts_with("unsupported plan sidecar ")
        || reason.starts_with("unsupported pending plan sidecar ")
        || reason.starts_with("plan sidecar digest does not match")
        || reason.starts_with("plan sidecar contains host path outside")
        || reason.starts_with("plan sidecar contains an inadmissible missing outside manifest path")
        || reason.starts_with("pending plan sidecar ")
        || reason == "host Cargo config path is not UTF-8"
}

pub(crate) fn has_workspace_manifest(workspace: &WorkspaceFs) -> bool {
    let root = SourceRoot::from_workspace(workspace);
    SourceRel::new("Cargo.toml")
        .ok()
        .and_then(|rel| root.stat_optional(&rel).ok().flatten())
        .is_some()
}

/// Read-only sidecar validation preserving v2/CLI captures (`effective_settings_digest: None`)
/// while verifying live `effective_settings_digest` on every static-planned v3 sidecar.
pub(crate) fn validate_sidecar_for_inputs_checked(
    expected: &Path,
    inputs: &UnitInputSet,
    canonical_digest: [u8; 32],
    workspace: &WorkspaceFs,
    setup: &impl Fn(SetupReason) -> SetupRequired,
) -> SidecarValidation {
    let (options, env) = effective_plan_config(workspace);
    let settings = SettingsKey::capture(options, env);
    let key = SidecarCacheKey {
        expected,
        workspace,
        canonical_digest,
        settings: &settings,
    };
    let observed_before_ns = now_ns();
    let cache = SidecarValidationCache::shared();
    if inputs.declared_digest == Some(canonical_digest)
        && workspace.revalidate_admitted_label().is_ok()
        && let Some((sidecar, raw_digest)) = cache.get_at(&key, observed_before_ns)
    {
        return SidecarValidation::Current {
            sidecar,
            raw_digest,
        };
    }
    let (state, raw_digest) = read_sidecar_for_inputs_with_digest(expected, canonical_digest);
    let sidecar = match state {
        SidecarState::Absent => {
            cache.remove(&key);
            return SidecarValidation::Absent;
        }
        SidecarState::Matched(sidecar) => sidecar,
        SidecarState::Invalid(msg) => {
            cache.remove(&key);
            return SidecarValidation::FailClosed(setup(SetupReason::SourcesChanged(
                format_sidecar_invalid(msg),
            )));
        }
    };
    let expected_settings = if sidecar.effective_settings_digest.is_some() {
        match compute_effective_settings_digest_for_inputs_with_probes_with_env(
            workspace,
            inputs,
            &sidecar.derive_cache_probes,
            &sidecar.missing_outside_manifests,
            &settings.options,
            &settings.env,
        ) {
            Ok(digest) => Some(digest),
            Err(err) => {
                cache.remove(&key);
                return SidecarValidation::Drift {
                    reason: format!("effective settings check failed: {err}"),
                    raw_digest,
                };
            }
        }
    } else {
        None
    };
    match check_plan_sidecar_with_settings(
        inputs,
        &sidecar,
        workspace,
        &settings.options.host_scope,
        expected_settings,
    ) {
        Ok(PlanCheckOutcome::Unchanged) => {
            let raw_digest = raw_digest.expect("matched sidecar carries raw digest");
            cache.insert_at(&key, inputs, (&sidecar, raw_digest), observed_before_ns);
            SidecarValidation::Current {
                sidecar,
                raw_digest,
            }
        }
        Ok(PlanCheckOutcome::NeedsPlan { reason, .. }) if is_sidecar_integrity_error(&reason) => {
            cache.remove(&key);
            SidecarValidation::FailClosed(setup(SetupReason::SourcesChanged(reason)))
        }
        Ok(PlanCheckOutcome::NeedsPlan { reason, .. }) => {
            cache.remove(&key);
            SidecarValidation::Drift { reason, raw_digest }
        }
        Err(err) => {
            cache.remove(&key);
            SidecarValidation::FailClosed(setup(SetupReason::InvalidInputs(format!(
                "check plan inputs: {err:#}"
            ))))
        }
    }
}

pub(crate) fn plan_static_for_workspace(
    workspace: &WorkspaceFs,
) -> Result<StaticPlanOutput, StaticPlanError> {
    let (options, env) = effective_plan_config(workspace);
    #[cfg(any(test, feature = "test-support"))]
    static_plan_test_hooks::with_entry(workspace, |entry| {
        if let Some(counter) = &entry.plan_calls {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    });
    plan_and_walk_static_with_env(workspace, &options, &env)
}

pub(crate) fn host_scope_for_workspace(workspace: &WorkspaceFs) -> HostConfigScope {
    effective_plan_config(workspace).0.host_scope
}

pub(crate) fn run_before_publish_hook(workspace: &WorkspaceFs, expected: &Path) {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(Some(hook)) =
        static_plan_test_hooks::with_entry(workspace, |entry| entry.before_publish.take())
    {
        hook(expected);
    }
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = (workspace, expected);
}

/// Composite read-only settings/config/toolchain tag folded into `auto_build_failure_key`.
#[must_use]
pub fn cold_settings_failure_tag(workspace: &WorkspaceFs) -> String {
    let (options, env) = effective_plan_config(workspace);
    let mut hasher = Sha256::new();
    hasher.update(b"rmc.cold-settings-failure-tag.v1\0");
    hasher.update([u8::from(static_plan_disabled())]);
    match compute_effective_settings_digest_with_inputs(workspace, &options, &env, &[]) {
        Ok(digest) => hasher.update(digest),
        Err(err) => {
            hasher.update(b"err:");
            hasher.update(err.to_string().as_bytes());
        }
    }
    let root = SourceRoot::from_workspace(workspace);
    for rel_str in [
        "Cargo.lock",
        "rust-toolchain",
        "rust-toolchain.toml",
        ".cargo/config.toml",
        ".cargo/config",
        "rmc.toml",
    ] {
        hasher.update(rel_str.as_bytes());
        if let Some(read) = SourceRel::new(rel_str)
            .ok()
            .and_then(|rel| root.read_bounded(&rel, MAX_READ_BYTES).ok())
        {
            hasher.update(Sha256::digest(read.bytes()));
        }
        hasher.update(b"\0");
    }
    format!("{:x}", hasher.finalize())
}

fn effective_plan_config(workspace: &WorkspaceFs) -> (StaticPlanOptions, BTreeMap<String, String>) {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(pair) = static_plan_test_hooks::with_entry(workspace, |entry| {
        let env = entry.env.clone().unwrap_or_else(process_cargo_env);
        (entry.options.clone(), env)
    }) {
        return pair;
    }
    let _ = workspace;
    (StaticPlanOptions::default(), process_cargo_env())
}

/// Deterministic per-workspace test seams for static-plan options, env, counters, and CAS races.
#[cfg(any(test, feature = "test-support"))]
pub mod static_plan_test_hooks {
    use std::collections::{BTreeMap, HashMap};
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex, OnceLock, PoisonError};

    use rmc_graph_build::static_plan::StaticPlanOptions;
    use rmc_workspace_fs::{RootIdentity, WorkspaceFs};

    #[derive(Default)]
    pub struct StaticPlanTestConfig {
        pub options: StaticPlanOptions,
        pub env: Option<BTreeMap<String, String>>,
        pub plan_calls: Option<Arc<AtomicUsize>>,
        pub before_publish: Option<Box<dyn FnOnce(&Path) + Send>>,
    }

    fn hooks() -> &'static Mutex<HashMap<RootIdentity, StaticPlanTestConfig>> {
        static HOOKS: OnceLock<Mutex<HashMap<RootIdentity, StaticPlanTestConfig>>> =
            OnceLock::new();
        HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub struct StaticPlanTestGuard {
        identity: RootIdentity,
    }

    impl Drop for StaticPlanTestGuard {
        fn drop(&mut self) {
            hooks()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.identity);
        }
    }

    pub fn install(workspace: &WorkspaceFs, config: StaticPlanTestConfig) -> StaticPlanTestGuard {
        let identity = workspace.identity();
        hooks()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(identity, config);
        StaticPlanTestGuard { identity }
    }

    pub fn update(workspace: &WorkspaceFs, f: impl FnOnce(&mut StaticPlanTestConfig)) {
        with_entry(workspace, f);
    }

    pub(super) fn with_entry<R>(
        workspace: &WorkspaceFs,
        f: impl FnOnce(&mut StaticPlanTestConfig) -> R,
    ) -> Option<R> {
        hooks()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&workspace.identity())
            .map(f)
    }
}

#[cfg(test)]
#[path = "../tests/static_plan_bridge_tests.rs"]
mod tests;
