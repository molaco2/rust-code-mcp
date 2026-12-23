//! Bounded stat-validated LRU cache for `PlanSidecar` validation results.
//!
//! Skips re-reading `.plan.json`, Cargo configs, manifests, and watched directories on warm
//! `workspace(status)` probes. Enforces the 2-second "racy git" guard across all watched
//! inputs and never holds its mutex across filesystem I/O.

use std::collections::BTreeMap;
use std::error::Error as _;
use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rmc_graph_build::UnitInputSet;
use rmc_graph_build::static_plan::StaticPlanOptions;
use rmc_graph_build::unit_inputs::SourceOwnership;
use rmc_graph_build::unit_walk::{
    DirListingState, FileHashState, HostConfigScope, PlanSidecar, PresenceState,
    collect_host_config_paths, pending_sidecar_path_for, resolve_cargo_home, sidecar_path_for,
};
use rmc_workspace_fs::{
    ErrorCode, FileIdentity, FileKind, HostRel, HostRoot, MAX_DIRECTORY_ENTRIES, MAX_READ_BYTES,
    RACY_WINDOW_NS, RootIdentity, SourceRel, SourceRoot, WorkspaceFs,
};

pub(crate) const SIDECAR_VALIDATION_CACHE_CAPACITY: usize = 16;

/// Tri-state non-symlink stat result: `None` = error/symlink, `Some(None)` = absent, `Some(Some(id))` = present.
type Probe = Option<Option<FileIdentity>>;

/// Exact effective planning settings key compared structurally on cache lookups.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct SettingsKey {
    pub(crate) options: StaticPlanOptions,
    pub(crate) env: BTreeMap<String, String>,
    cargo_home_env: Option<OsString>,
    home_env: Option<OsString>,
}

impl SettingsKey {
    pub(crate) fn capture(options: StaticPlanOptions, env: BTreeMap<String, String>) -> Self {
        Self {
            options,
            env,
            cargo_home_env: std::env::var_os("CARGO_HOME"),
            home_env: std::env::var_os("HOME"),
        }
    }
}

pub(crate) struct SidecarCacheKey<'a> {
    pub(crate) expected: &'a Path,
    pub(crate) workspace: &'a WorkspaceFs,
    pub(crate) canonical_digest: [u8; 32],
    pub(crate) settings: &'a SettingsKey,
}

enum Watch {
    Host(PathBuf, Option<FileIdentity>),
    Workspace(String, Option<FileIdentity>),
    WorkspaceRegular(String),
}

struct CachedEntry {
    expected: PathBuf,
    workspace_identity: RootIdentity,
    canonical_digest: [u8; 32],
    settings: SettingsKey,
    observed_at_ns: i128,
    watches: Vec<Watch>,
    sidecar: PlanSidecar,
    raw_digest: [u8; 32],
}

impl CachedEntry {
    fn matches_slot(&self, key: &SidecarCacheKey<'_>) -> bool {
        self.expected == key.expected && self.workspace_identity == key.workspace.identity()
    }
}

/// Bounded LRU cache of validated `PlanSidecar` checks keyed by `(expected, workspace_identity)`.
pub(crate) struct SidecarValidationCache {
    capacity: usize,
    entries: Mutex<Vec<Arc<CachedEntry>>>,
}

impl SidecarValidationCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(Vec::with_capacity(capacity)),
        }
    }

    pub(crate) fn shared() -> &'static Self {
        static SHARED: OnceLock<SidecarValidationCache> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(SIDECAR_VALIDATION_CACHE_CAPACITY))
    }

    pub(crate) fn get_at(
        &self,
        key: &SidecarCacheKey<'_>,
        now_ns: i128,
    ) -> Option<(PlanSidecar, [u8; 32])> {
        let candidate = self
            .entries
            .lock()
            .ok()?
            .iter()
            .find(|e| e.matches_slot(key))
            .cloned()?;
        let valid = verify_entry(&candidate, key, now_ns);
        if let Ok(mut entries) = self.entries.lock() {
            if valid {
                if let Some(pos) = entries.iter().position(|e| Arc::ptr_eq(e, &candidate)) {
                    entries[..=pos].rotate_right(1);
                }
            } else {
                entries.retain(|e| !Arc::ptr_eq(e, &candidate));
            }
        }
        valid.then(|| (candidate.sidecar.clone(), candidate.raw_digest))
    }

    pub(crate) fn insert_at(
        &self,
        key: &SidecarCacheKey<'_>,
        inputs: &UnitInputSet,
        (sidecar, raw_digest): (&PlanSidecar, [u8; 32]),
        observed_at_ns: i128,
    ) -> bool {
        let watches = (self.capacity > 0)
            .then(|| WatchCollector::collect(key, inputs, sidecar, observed_at_ns))
            .flatten();
        let Some(watches) = watches else {
            self.remove(key);
            return false;
        };
        let entry = Arc::new(CachedEntry {
            expected: key.expected.to_path_buf(),
            workspace_identity: key.workspace.identity(),
            canonical_digest: key.canonical_digest,
            settings: key.settings.clone(),
            observed_at_ns,
            watches,
            sidecar: sidecar.clone(),
            raw_digest,
        });
        let Ok(mut entries) = self.entries.lock() else {
            return false;
        };
        entries.retain(|e| !e.matches_slot(key));
        entries.insert(0, entry);
        entries.truncate(self.capacity);
        true
    }

    pub(crate) fn remove(&self, key: &SidecarCacheKey<'_>) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.retain(|e| !e.matches_slot(key));
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().map_or(0, |entries| entries.len())
    }
}

fn is_settled_time(mtime_ns: i128, now_ns: i128) -> bool {
    mtime_ns > 0 && now_ns > 0 && now_ns.checked_sub(mtime_ns) >= Some(RACY_WINDOW_NS)
}

fn settled_id(id: FileIdentity, kind: FileKind, now_ns: i128) -> Option<FileIdentity> {
    let within_limit = kind != FileKind::Regular || id.size() <= MAX_READ_BYTES as u64;
    (id.file_type() == kind && within_limit && is_settled_time(id.mtime_ns(), now_ns)).then_some(id)
}

fn stat_workspace(root: &SourceRoot, path: &str) -> Probe {
    let rel = if path.is_empty() {
        SourceRel::root()
    } else {
        SourceRel::new(path).ok()?
    };
    root.stat_optional(&rel).ok()
}

fn stat_absolute(path: &Path) -> Probe {
    let (parent, name) = (
        path.is_absolute().then(|| path.parent())??,
        path.file_name()?,
    );
    let root = match HostRoot::open(parent) {
        Ok(root) => root.handle(),
        Err(err)
            if err.code() == ErrorCode::RootUnavailable
                && err
                    .source()
                    .and_then(|s| s.downcast_ref::<std::io::Error>())
                    .is_some_and(|io| {
                        matches!(io.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                    }) =>
        {
            return Some(None);
        }
        Err(_) => return None,
    };
    root.stat_optional(&HostRel::from_path(Path::new(name)).ok()?)
        .ok()
}

struct WatchCollector {
    now_ns: i128,
    watches: Vec<Watch>,
}

impl WatchCollector {
    fn collect(
        key: &SidecarCacheKey<'_>,
        inputs: &UnitInputSet,
        sidecar: &PlanSidecar,
        now_ns: i128,
    ) -> Option<Vec<Watch>> {
        let ws_root = inputs
            .source_roots
            .iter()
            .find(|root| root.ownership == SourceOwnership::Workspace)
            .map(|root| Path::new(&root.path))?;
        let mut collector = Self {
            now_ns,
            watches: Vec::new(),
        };
        collector.collect_host(key.expected, sidecar, &key.settings.options, ws_root)?;
        collector.collect_workspace(key.workspace, sidecar)?;
        Some(collector.watches)
    }

    fn watch_opt(&self, probe: Probe, kind: FileKind) -> Probe {
        match probe? {
            None => Some(None),
            Some(id) => Some(Some(settled_id(id, kind, self.now_ns)?)),
        }
    }

    fn watch_file(&self, state: &FileHashState, probe: Probe) -> Probe {
        match (state, self.watch_opt(probe, FileKind::Regular)?) {
            (FileHashState::Absent, None) => Some(None),
            (FileHashState::Present { .. }, Some(id)) => Some(Some(id)),
            _ => None,
        }
    }

    fn collect_host(
        &mut self,
        expected: &Path,
        sidecar: &PlanSidecar,
        options: &StaticPlanOptions,
        ws_root: &Path,
    ) -> Option<()> {
        let pending = pending_sidecar_path_for(expected);
        if stat_absolute(&pending)?.is_some() {
            return None;
        }
        let sidecar_path = sidecar_path_for(expected);
        let sidecar_id = settled_id(
            stat_absolute(&sidecar_path)??,
            FileKind::Regular,
            self.now_ns,
        )?;
        self.watches.push(Watch::Host(pending, None));
        self.watches
            .push(Watch::Host(sidecar_path, Some(sidecar_id)));

        let scope = &options.host_scope;
        let mut matched = 0usize;
        for path in collect_host_config_paths(ws_root, scope) {
            let state = sidecar
                .host_config_files
                .get(path.to_str()?)
                .inspect(|_| matched += 1)
                .unwrap_or(&FileHashState::Absent);
            let watched = self.watch_file(state, stat_absolute(&path))?;
            self.watches.push(Watch::Host(path, watched));
        }
        if matched != sidecar.host_config_files.len() {
            return None;
        }
        for manifest in sidecar.missing_outside_manifests.keys() {
            self.watches
                .push(Watch::Host(PathBuf::from(manifest), None));
        }
        if sidecar.effective_settings_digest.is_some() && options.allow_registry_derive_catalog {
            self.collect_registry(ws_root, scope)?;
        }
        Some(())
    }

    fn collect_registry(&mut self, ws_root: &Path, scope: &HostConfigScope) -> Option<()> {
        let Some(cargo_home) = resolve_cargo_home(ws_root, scope) else {
            return Some(());
        };
        let registry_src = cargo_home.join("registry").join("src");
        let watched = self.watch_opt(stat_absolute(&registry_src), FileKind::Directory)?;
        self.watches
            .push(Watch::Host(registry_src.clone(), watched));
        if watched.is_none() {
            return Some(());
        }
        let root = HostRoot::open(&registry_src).ok()?.handle();
        let listing = root
            .read_dir_exact_bounded(&HostRel::root(), MAX_DIRECTORY_ENTRIES)
            .ok()?;
        for entry in listing.entries() {
            let Some(name) = entry.name().to_str().filter(|n| !n.starts_with('.')) else {
                continue;
            };
            let child = registry_src.join(name);
            let cid = stat_absolute(&child)??;
            if cid.file_type() == FileKind::Directory {
                let id = settled_id(cid, FileKind::Directory, self.now_ns)?;
                self.watches.push(Watch::Host(child, Some(id)));
            }
        }
        Some(())
    }

    fn collect_workspace(&mut self, workspace: &WorkspaceFs, sidecar: &PlanSidecar) -> Option<()> {
        let root = SourceRoot::from_workspace(workspace);
        for (path, state) in &sidecar.workspace_files {
            let watched = self.watch_file(state, stat_workspace(&root, path))?;
            self.watches.push(Watch::Workspace(path.clone(), watched));
        }
        if sidecar.effective_settings_digest.is_some() {
            for path in [".cargo/config", ".cargo/config.toml", "rmc.toml"] {
                if !sidecar.workspace_files.contains_key(path) {
                    let watched = self.watch_opt(stat_workspace(&root, path), FileKind::Regular)?;
                    self.watches
                        .push(Watch::Workspace(path.to_owned(), watched));
                }
            }
        }
        for (dir, state) in &sidecar.workspace_dirs {
            let watched = match (state, stat_workspace(&root, dir)?) {
                (DirListingState::Absent, None) => None,
                (DirListingState::Present { .. }, Some(id)) => {
                    Some(settled_id(id, FileKind::Directory, self.now_ns)?)
                }
                (DirListingState::NotDirectory, Some(id)) => {
                    Some(settled_id(id, FileKind::Regular, self.now_ns)?)
                }
                _ => return None,
            };
            self.watches.push(Watch::Workspace(dir.clone(), watched));
        }
        for (path, state) in &sidecar.workspace_presence_files {
            match state {
                PresenceState::Present => self.watches.push(Watch::WorkspaceRegular(path.clone())),
                PresenceState::Absent => self.watches.push(Watch::Workspace(path.clone(), None)),
                PresenceState::Unreadable => return None,
            }
        }
        Some(())
    }
}

fn verify_entry(entry: &CachedEntry, key: &SidecarCacheKey<'_>, now_ns: i128) -> bool {
    if entry.canonical_digest != key.canonical_digest || entry.settings != *key.settings {
        return false;
    }
    let root = SourceRoot::from_workspace(key.workspace);
    entry.watches.iter().all(|watch| match watch {
        Watch::Host(path, want) => {
            matches_settled(*want, stat_absolute(path), entry.observed_at_ns, now_ns)
        }
        Watch::Workspace(path, want) => matches_settled(
            *want,
            stat_workspace(&root, path),
            entry.observed_at_ns,
            now_ns,
        ),
        Watch::WorkspaceRegular(path) => matches!(
            stat_workspace(&root, path),
            Some(Some(id)) if id.file_type() == FileKind::Regular
        ),
    })
}

fn matches_settled(
    want: Option<FileIdentity>,
    observed: Probe,
    observed_at_ns: i128,
    now_ns: i128,
) -> bool {
    match (want, observed) {
        (None, Some(None)) => true,
        (Some(expected), Some(Some(got))) if got == expected => {
            is_settled_time(got.mtime_ns(), now_ns)
                && is_settled_time(got.mtime_ns(), observed_at_ns)
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "../tests/sidecar_cache-tests.rs"]
mod tests;
