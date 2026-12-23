// rmc-boundary: legacy-cargo
//! P08 08.19: proof-read-set freshness regressions. Each case plans a proof-dependent edit, keeps
//! its write targets unchanged and changes exactly one input; the edit refuses before any source
//! byte changes, leaves no stage file, created directory or journal, and rebuilds nothing first.
//! One case (review R3 finding 1) applies instead and checks the recorded Explicit configuration limit.
//!
//! Explicit-mode cases start no process: `CARGO`/`RUSTC` run a counting script (any thread) and the
//! runtime's worker guards refuse planning processes; direct calls also use the thread guards.
//! Cargo-mode cases run `cargo metadata` (Cargo planning is process-based). Every runtime case holds
//! the environment lock, so runtime cases never overlap even when the harness runs tests in parallel.
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use rmc_edit_driver::test_support::{ApplyHook, install_apply_hook};
use rmc_edit_driver::{
    CallsiteFill, EditError, EditRefusal, EditRefusalCode, EditSession, EditSessionError, EditVerb,
    ParameterChange, ProofStaleCause, SignatureCallsitePolicy, SignatureChange, VerbTarget,
};
use rmc_graph_build::native::{CompilationDomain, PlanningProcessObserver};
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceDiscovery, SourceOwnership,
    SourceRootInput, UnitInputSet, UnitInputs,
};
use rmc_graph_build::{
    BuildOptions, UnitPlanSource, build_and_persist, live_toolchain_identity,
    live_toolchain_identity_with_options,
};
use rmc_graph_model::{ProofReadKey, ProofRoot};
use rmc_graph_store::{CaptureExclusions, ExplicitInputFile, WorkspaceGraphStore, open_current};
use rmc_runtime::{ActEdit, PlanToken, RuntimeState};
use rmc_workspace_fs::{ArtifactRoot, WorkspaceFs, WorkspaceRoot};
use sha2::{Digest, Sha256};

// ---- shared helpers ----

/// Explicit runtime cases point `CARGO`/`RUSTC` at a counting script; Cargo cases need the real
/// tools and change the planning environment. Each holds this lock while it does.
static ENVIRONMENT: Mutex<()> = Mutex::new(());

fn environment() -> MutexGuard<'static, ()> {
    ENVIRONMENT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Every entry below `root` except the top-level `skip`: a file by its content hash, a directory as
/// `dir`. Stage files and created directories show up here too.
fn tree(root: &Path, skip: &str) -> Result<BTreeMap<String, String>> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root)?.to_string_lossy().into_owned();
            if relative == skip {
                continue;
            }
            if std::fs::symlink_metadata(&path)?.is_dir() {
                entries.insert(relative, "dir".to_owned());
                pending.push(path);
            } else {
                entries.insert(
                    relative,
                    sha(&std::fs::read(&path)?)
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect(),
                );
            }
        }
    }
    Ok(entries)
}

fn names(directory: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(directory)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// No journal is left for recovery: no file under the artifact journal and nothing to recover.
fn assert_no_journal(
    runtime: &RuntimeState,
    workspace: &WorkspaceFs,
    artifacts: &Path,
) -> Result<()> {
    let journal = artifacts.join(".rmc-journal");
    if journal.exists() {
        let files = tree(&journal, "")?
            .into_iter()
            .filter(|(_, kind)| kind != "dir")
            .collect::<Vec<_>>();
        assert!(files.is_empty(), "journal residue: {files:?}");
    }
    assert!(
        !rmc_edit_driver::recover_workspace_journal(workspace, runtime.artifact_root())?,
        "no transaction is left to recover"
    );
    Ok(())
}

/// One input file change and its exact undo.
#[derive(Clone)]
struct Change {
    file: PathBuf,
    new: Vec<u8>,
    old: Option<Vec<u8>>,
}

impl Change {
    fn write(file: PathBuf, new: &str) -> Self {
        let old = std::fs::read(&file).ok();
        Self {
            file,
            new: new.as_bytes().to_vec(),
            old,
        }
    }
    fn append(file: PathBuf, tail: &str) -> Result<Self> {
        let old = std::fs::read(&file)?;
        let new = [old.as_slice(), tail.as_bytes()].concat();
        Ok(Self {
            file,
            new,
            old: Some(old),
        })
    }
    fn make(&self) -> std::io::Result<()> {
        std::fs::write(&self.file, &self.new)
    }
    fn restore(&self) -> std::io::Result<()> {
        match &self.old {
            Some(old) => std::fs::write(&self.file, old),
            None => std::fs::remove_file(&self.file),
        }
    }
    fn made(self) -> Result<Self> {
        self.make()?;
        Ok(self)
    }
}

/// The proof check's refusal: its cause (display text) and one changed input key it names.
struct Stale {
    cause: &'static str,
    key: Option<&'static str>,
}

const WORKSPACE_SOURCES: &str = "the admitted WorkspaceSources inputs changed";

impl Stale {
    fn check(&self, text: &str, paths: &[String]) {
        assert!(
            text.contains(&format!("edit proof is stale: {}", self.cause)),
            "{text}"
        );
        if let Some(key) = self.key {
            assert!(
                paths.iter().any(|path| path == key),
                "{key} not in {paths:?}: {text}"
            );
        }
    }
    /// A session validation of a proof read set.
    fn session(&self, error: &EditSessionError) {
        let EditSessionError::ProofStale { paths, .. } = error else {
            panic!("expected a stale proof: {error}")
        };
        self.check(&error.to_string(), paths);
    }
    /// An apply refusal (proof admission or final check): a stale plan the caller re-simulates.
    fn apply(&self, op: &EditVerb, error: &EditError) {
        let EditError::StaleProof { paths, .. } = error else {
            panic!("expected a stale proof refusal: {error}")
        };
        self.check(&error.to_string(), paths);
        assert_eq!(
            EditRefusal::from_error(op, error).map(|refusal| refusal.code),
            Some(EditRefusalCode::ApplyRejected)
        );
    }
}

/// Explicit mode starts no process on any thread: `CARGO` and `RUSTC` run a script that counts
/// its runs and fails. Both variables are restored on drop, before the lock is released.
struct NoProcesses {
    _directory: tempfile::TempDir,
    count: PathBuf,
    saved: Vec<(&'static str, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl NoProcesses {
    fn install() -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let lock = environment();
        let directory = tempfile::tempdir()?;
        let count = directory.path().join("count");
        let tool = directory.path().join("tool");
        std::fs::write(
            &tool,
            format!(
                "#!/bin/sh\nprintf '1\\n' >> '{}'\nexit 91\n",
                count.display()
            ),
        )?;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755))?;
        let saved = ["CARGO", "RUSTC"]
            .map(|name| (name, std::env::var_os(name)))
            .to_vec();
        // SAFETY: every test that reads or changes the process environment holds `ENVIRONMENT`.
        unsafe {
            std::env::set_var("CARGO", &tool);
            std::env::set_var("RUSTC", &tool);
        }
        Ok(Self {
            _directory: directory,
            count,
            saved,
            _lock: lock,
        })
    }
    fn runs(&self) -> usize {
        std::fs::read_to_string(&self.count)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }
}

impl Drop for NoProcesses {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            // SAFETY: as in `install`; the lock is still held (fields drop after this).
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}

// ---- Explicit fixture ----

const LIB: &str = "pub mod consumer;\npub fn target() -> u32 { 1 }\n";
const CONSUMER: &str = "pub fn consume() -> u32 { 2 }\n";
const USES_TARGET: &str = "pub fn consume() -> u32 { crate::target() }\n";
/// P09 E3b: the library of the two-unit layout ([`Layout::consumer_unit`]) and its consumer's use.
const SOLO_LIB: &str = "pub fn target() -> u32 { 1 }\n";
const CONSUMER_CRATE_USES_TARGET: &str = "pub fn consume() -> u32 { fixture::target() }\n";
const DEPENDENCY: &str = "pub fn support() -> u32 { 3 }\n";
/// A verified std-root `core` crate root; no unit links it.
const CORE: &str = "#![no_core]\npub mod marker {}\n";

fn unit(
    id: &str,
    root_id: &str,
    root: &str,
    sources: &[(&str, &str)],
    discovery: Vec<SourceDiscovery>,
) -> UnitInputs {
    UnitInputs {
        external_aliases: Default::default(),
        cfg_profile: None,
        external_names: Default::default(),
        id: id.into(),
        package_id: format!("{id}@1"),
        package_name: id.into(),
        crate_name: id.into(),
        target_name: id.into(),
        target_kind: "lib".into(),
        source_root: root_id.into(),
        root: root.into(),
        edition: "2021".into(),
        target_triple: "fixture-target".into(),
        domain: CompilationDomain::Target,
        cfg: BTreeSet::new(),
        cfg_completeness: InputCompleteness::Complete,
        features: BTreeSet::new(),
        check_cfg: BTreeSet::new(),
        semantic_options: BTreeMap::new(),
        dependency_aliases: BTreeMap::new(),
        sources: sources
            .iter()
            .map(|(path, text)| (path.to_string(), sha(text.as_bytes())))
            .collect(),
        discovery,
        generated: GeneratedInputs {
            completeness: InputCompleteness::Complete,
            ..Default::default()
        },
    }
}

/// The workspace of an Explicit fixture: `src/lib.rs`, the other workspace sources, directories
/// that exist without being sources, the workspace unit's source discovery, whether the
/// dependency unit and a std root exist, and whether `src/consumer.rs` is the root of a second
/// workspace unit (not a source of `fixture`).
struct Layout {
    lib: &'static str,
    sources: Vec<(&'static str, &'static str)>,
    directories: Vec<&'static str>,
    discovery: Vec<SourceDiscovery>,
    dependency: bool,
    std_root: bool,
    consumer_unit: bool,
}

impl Layout {
    /// The standard layout (see [`Explicit`]).
    fn standard(std_root: bool) -> Self {
        Self {
            lib: LIB,
            sources: vec![("src/consumer.rs", CONSUMER)],
            directories: Vec::new(),
            discovery: vec![
                SourceDiscovery::Absent {
                    path: "src/consumer/mod.rs".into(),
                },
                SourceDiscovery::Absent {
                    path: "src/missing.rs".into(),
                },
                src_directory(&["consumer.rs", "lib.rs"]),
            ],
            dependency: true,
            std_root,
            consumer_unit: false,
        }
    }

    /// P09 E3b: the proof-only consumer in its own unit. `src/lib.rs` declares no module and
    /// `src/consumer.rs` is the root of the library `consumer`, which depends on `fixture`; the
    /// rename's consumer-scope census covers the crate `fixture` only, so the consumer is an
    /// admitted source the plan never reads (no token baseline), as the standard layout's module
    /// was before the census.
    fn consumer_unit() -> Self {
        Self {
            lib: SOLO_LIB,
            discovery: Vec::new(),
            consumer_unit: true,
            ..Self::standard(false)
        }
    }
}

fn src_directory(names: &[&str]) -> SourceDiscovery {
    SourceDiscovery::Directory {
        path: "src".into(),
        names: names.iter().map(|name| (*name).to_owned()).collect(),
    }
}

/// A native snapshot from exact supplied units. The standard layout: the workspace crate `fixture`
/// (`src/lib.rs` with `pub mod consumer;`), a declared negative `src/missing.rs`, the declared
/// directory `src`, a dependency root, optionally a std root, and the selected input file `units.json`.
struct Explicit {
    _temp: tempfile::TempDir,
    base: PathBuf,
    path: PathBuf,
    workspace: WorkspaceFs,
    options: BuildOptions,
    runtime: RuntimeState,
    published: String,
}

impl Explicit {
    fn new(std_root: bool) -> Result<Self> {
        Self::with_layout(Layout::standard(std_root))
    }

    fn with_layout(layout: Layout) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = std::fs::canonicalize(temp.path())?;
        let path = base.join("workspace");
        std::fs::create_dir_all(path.join("src"))?;
        std::fs::create_dir(base.join("artifacts"))?;
        // No Cargo.toml: exact supplied units never use Cargo discovery.
        let sources = [("src/lib.rs", layout.lib)]
            .into_iter()
            .chain(layout.sources.iter().copied())
            .collect::<Vec<_>>();
        for (file, text) in &sources {
            std::fs::write(path.join(file), text)?;
        }
        for directory in &layout.directories {
            std::fs::create_dir_all(path.join(directory))?;
        }
        let workspace = WorkspaceRoot::open(&path)?.handle();
        let (own, consumer): (Vec<_>, Vec<_>) = sources
            .iter()
            .copied()
            .partition(|(file, _)| !(layout.consumer_unit && *file == "src/consumer.rs"));
        let mut local = unit("fixture", "workspace", "src/lib.rs", &own, layout.discovery);
        let mut source_roots = vec![SourceRootInput {
            id: "workspace".into(),
            path: workspace.admitted_label().display().to_string(),
            ownership: SourceOwnership::Workspace,
        }];
        let mut units = Vec::new();
        if layout.dependency {
            std::fs::create_dir(base.join("dependency"))?;
            std::fs::write(base.join("dependency/lib.rs"), DEPENDENCY)?;
            local
                .dependency_aliases
                .insert("dep".into(), "dependency".into());
            source_roots.push(SourceRootInput {
                id: "dependency".into(),
                path: base.join("dependency").display().to_string(),
                ownership: SourceOwnership::Dependency,
            });
            units.push(unit(
                "dependency",
                "dependency",
                "lib.rs",
                &[("lib.rs", DEPENDENCY)],
                Vec::new(),
            ));
        }
        units.insert(0, local);
        if layout.consumer_unit {
            let mut consumer = unit(
                "consumer",
                "workspace",
                "src/consumer.rs",
                &consumer,
                Vec::new(),
            );
            consumer
                .dependency_aliases
                .insert("fixture".into(), "fixture".into());
            units.insert(1, consumer);
        }
        if layout.std_root {
            std::fs::create_dir_all(base.join("library/core/src"))?;
            std::fs::write(base.join("library/core/src/lib.rs"), CORE)?;
            source_roots.push(SourceRootInput {
                id: "rust-src".into(),
                path: base.join("library").display().to_string(),
                ownership: SourceOwnership::Std,
            });
            units.push(unit(
                "core",
                "rust-src",
                "core/src/lib.rs",
                &[("core/src/lib.rs", CORE)],
                Vec::new(),
            ));
        }
        let inputs = UnitInputSet {
            schema: 1,
            producer: ProducerIdentity {
                producer: "native-proof-freshness-v1".into(),
                compiler: "supplied-compiler-v1".into(),
                bridge: "supplied-bridge-v1".into(),
            },
            host_triple: "fixture-target".into(),
            target_triple: "fixture-target".into(),
            source_roots,
            units,
            declared_digest: None,
            cfg_profiles: Default::default(),
            external_packages: Default::default(),
        };
        let units_json = serde_json::to_vec(&inputs)?;
        std::fs::write(path.join("units.json"), &units_json)?;
        let options = BuildOptions {
            plan_source: UnitPlanSource::Explicit(inputs),
            input_file_witness: Some(ExplicitInputFile::in_workspace(
                "units.json".into(),
                sha(&units_json),
            )),
            ..Default::default()
        };
        let runtime = RuntimeState::standalone_with_build_options(
            ArtifactRoot::open(&base.join("artifacts"))?,
            options.clone(),
        )?;
        let observer = PlanningProcessObserver::install(true);
        let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
        let published = runtime
            .build_graph_snapshot(&workspace, options.clone())?
            .graph_id;
        assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
        Ok(Self {
            _temp: temp,
            base,
            path,
            workspace,
            options,
            runtime,
            published,
        })
    }

    fn store(&self) -> Result<WorkspaceGraphStore> {
        self.runtime.workspace_graph_store(&self.workspace)
    }

    fn current_graph(&self) -> Result<String> {
        Ok(open_current(&self.store()?)?
            .context("a published snapshot")?
            .graph_id()
            .to_owned())
    }

    /// A session on the current snapshot, opened like the runtime opens one (process-free).
    fn session(&self) -> Result<EditSession> {
        let identity = live_toolchain_identity_with_options(&self.workspace, &self.options)?;
        Ok(EditSession::open_with_toolchain(
            self.workspace.clone(),
            self.store()?,
            &identity,
        )?)
    }

    /// Workspace, dependency and std roots (the artifact root is not source).
    fn tree(&self) -> Result<BTreeMap<String, String>> {
        tree(&self.base, "artifacts")
    }

    /// No byte, stage file or created directory changed, no journal is left, no graph was published.
    fn assert_unchanged(&self, expected: &BTreeMap<String, String>) -> Result<()> {
        assert_eq!(
            &self.tree()?,
            expected,
            "no source byte changed and no stage file or created directory remains"
        );
        assert_no_journal(&self.runtime, &self.workspace, &self.base.join("artifacts"))?;
        assert_eq!(
            self.current_graph()?,
            self.published,
            "no graph was published before the refusal"
        );
        Ok(())
    }

    fn lib(&self) -> Result<String> {
        Ok(std::fs::read_to_string(self.path.join("src/lib.rs"))?)
    }

    fn assert_renamed(&self, outcome: &ActEdit) -> Result<()> {
        self.assert_applied(outcome, "pub fn renamed()")
    }

    /// The act applied and `src/lib.rs` now holds `applied`.
    fn assert_applied(&self, outcome: &ActEdit, applied: &str) -> Result<()> {
        assert!(
            matches!(outcome, ActEdit::Applied { applied: true, .. }),
            "{outcome:?}"
        );
        assert!(
            self.lib()?.contains(applied),
            "{applied} not in {}",
            self.lib()?
        );
        Ok(())
    }
}

/// A proof-dependent edit on an Explicit fixture: the layout, the verb, and a text `src/lib.rs`
/// holds once the edit applied.
struct Case {
    layout: Layout,
    op: EditVerb,
    applied: &'static str,
}

impl Case {
    fn rename(std_root: bool) -> Self {
        Self {
            layout: Layout::standard(std_root),
            op: rename(),
            applied: "pub fn renamed()",
        }
    }
}

fn rename() -> EditVerb {
    EditVerb::Rename {
        target: VerbTarget::Qualified("fixture::target".into()),
        new_name: "renamed".into(),
    }
}

/// `create_module` under `fixture::consumer` writes `src/consumer.rs` and creates the directory
/// `src/consumer` (inside the declared directory `src`) with `src/consumer/inner.rs`.
fn create_inner() -> EditVerb {
    EditVerb::CreateModule {
        parent_module: VerbTarget::Qualified("fixture::consumer".into()),
        module_name: "inner".into(),
    }
}

fn consumer_uses_target(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(
        fixture.path.join("src/consumer.rs"),
        USES_TARGET,
    ))
}
fn consumer_crate_uses_target(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(
        fixture.path.join("src/consumer.rs"),
        CONSUMER_CRATE_USES_TARGET,
    ))
}
fn declared_absent_source_appears(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(
        fixture.path.join("src/missing.rs"),
        "pub fn appeared() {}\n",
    ))
}
fn declared_directory_gains_an_entry(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(fixture.path.join("src/notes.txt"), "notes\n"))
}
fn dependency_root_file_changes(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(
        fixture.base.join("dependency/lib.rs"),
        "pub fn support() -> u32 { 4 }\n",
    ))
}
fn std_root_file_changes(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(
        fixture.base.join("library/core/src/lib.rs"),
        "#![no_core]\npub mod marker {}\npub mod changed {}\n",
    ))
}
fn selected_input_file_changes(fixture: &Explicit) -> Result<Change> {
    Change::append(fixture.path.join("units.json"), "\n")
}

const DEPENDENCY_STALE: Stale = Stale {
    cause: "the admitted Dependency(\"dependency\") inputs changed",
    key: Some("dependency:lib.rs"),
};
const STD_STALE: Stale = Stale {
    cause: "the admitted Std(\"rust-src\") inputs changed",
    key: Some("rust-src:core/src/lib.rs"),
};
/// The selected input file is validated while the admitted state is recaptured; its reason may
/// name host paths, so the cause shows none.
const SELECTED_INPUT_STALE: Stale = Stale {
    cause: "an admitted input changed while it was recaptured",
    key: None,
};

/// Deferred act. The explicit catalog re-admission (P05, before the proof recompute) refuses a
/// declared-input change first; the token's own proof, validated by an independent session on the
/// same snapshot, refuses the same change; nothing is written or rebuilt; with the input restored
/// the same token applies.
async fn explicit_deferred(
    std_root: bool,
    change: impl FnOnce(&Explicit) -> Result<Change>,
    stale: Stale,
) -> Result<()> {
    explicit_deferred_case(Case::rename(std_root), change, stale).await
}

/// [`explicit_deferred`] for any case.
async fn explicit_deferred_case(
    case: Case,
    change: impl FnOnce(&Explicit) -> Result<Change>,
    stale: Stale,
) -> Result<()> {
    let processes = NoProcesses::install()?;
    let fixture = Explicit::with_layout(case.layout)?;
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.path, &case.op)
        .await?;
    let proof = simulated
        .effects
        .proof()
        .context("the edit is proof-dependent")?
        .clone();
    assert_eq!(
        simulated.token.proof_digest.as_deref(),
        Some(proof.content_digest().as_str())
    );
    let validator = fixture.session()?;
    let graph_before = fixture.current_graph()?;
    let change = change(&fixture)?.made()?;
    let expected = fixture.tree()?;
    let outcome = fixture
        .runtime
        .act_edit(&fixture.path, &case.op, Some(simulated.token.clone()))
        .await?;
    assert!(
        matches!(&outcome, ActEdit::Refused { reason, .. }
        if reason.starts_with("explicit input admission failed: ") && reason.ends_with("; re-simulate")),
        "{outcome:?}"
    );
    stale.session(
        &validator
            .validate_proof_read_set(&proof.reads, &CaptureExclusions::none())
            .expect_err("the token's proof refuses the changed input"),
    );
    drop(validator);
    assert_eq!(
        fixture.current_graph()?,
        graph_before,
        "no rebuild before the refusal"
    );
    fixture.assert_unchanged(&expected)?;
    change.restore()?;
    fixture.assert_applied(
        &fixture
            .runtime
            .act_edit(&fixture.path, &case.op, Some(simulated.token))
            .await?,
        case.applied,
    )?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// Immediate act: the input changes after compute (hook before the proof admission); the apply's
/// proof admission refuses the stale plan.
async fn explicit_immediate(
    std_root: bool,
    change: impl FnOnce(&Explicit) -> Result<Change>,
    stale: Stale,
) -> Result<()> {
    explicit_immediate_case(Case::rename(std_root), change, stale).await
}

/// [`explicit_immediate`] for any case.
async fn explicit_immediate_case(
    case: Case,
    change: impl FnOnce(&Explicit) -> Result<Change>,
    stale: Stale,
) -> Result<()> {
    let processes = NoProcesses::install()?;
    let fixture = Explicit::with_layout(case.layout)?;
    let before = fixture.tree()?;
    let change = change(&fixture)?;
    let hooked = change.clone();
    let _hook = install_apply_hook(&fixture.path, ApplyHook::BeforeAdmission, move || {
        hooked.make().expect("change the input after compute")
    })?;
    let error = fixture
        .runtime
        .act_edit(&fixture.path, &case.op, None)
        .await
        .expect_err("the proof admission refuses");
    stale.apply(
        &case.op,
        error
            .downcast_ref::<EditError>()
            .context("an edit-domain refusal")?,
    );
    assert_eq!(std::fs::read(&change.file)?, change.new, "the hook ran");
    change.restore()?;
    fixture.assert_unchanged(&before)?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

// ---- Explicit mode (process-free) ----

/// (1) A proof-only consumer gains a use of the renamed item. P09 E3b: the consumer is its own
/// unit ([`Layout::consumer_unit`]); a module of `fixture` is a census file of the rename.
#[tokio::test]
async fn explicit_deferred_act_refuses_a_proof_only_consumer_that_gains_a_use() -> Result<()> {
    explicit_deferred_case(
        Case {
            layout: Layout::consumer_unit(),
            op: rename(),
            applied: "pub fn renamed()",
        },
        consumer_crate_uses_target,
        Stale {
            cause: WORKSPACE_SOURCES,
            key: Some("workspace:src/consumer.rs"),
        },
    )
    .await
}

/// (1b) P09 EF2 (review composition finding 12): the proof-only consumer is a module of `fixture`,
/// so the rename's census reads it and it is a token baseline: the deferred act refuses its new use
/// on the token's drift check, before the explicit re-admission; nothing is written; with the
/// module restored the same token applies.
#[tokio::test]
async fn explicit_deferred_act_refuses_an_in_crate_consumer_module_that_gains_a_use() -> Result<()>
{
    let processes = NoProcesses::install()?;
    let fixture = Explicit::new(false)?;
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.path, &rename())
        .await?;
    assert!(
        simulated.token.base_hashes.contains_key("src/consumer.rs"),
        "the census reads the consumer module: {:?}",
        simulated.token.base_hashes
    );
    let change = consumer_uses_target(&fixture)?.made()?;
    let expected = fixture.tree()?;
    let outcome = fixture
        .runtime
        .act_edit(&fixture.path, &rename(), Some(simulated.token.clone()))
        .await?;
    assert!(
        matches!(&outcome, ActEdit::Refused { reason, .. } if reason == "a tracked file changed on disk since simulate; re-simulate"),
        "{outcome:?}"
    );
    fixture.assert_unchanged(&expected)?;
    change.restore()?;
    fixture.assert_renamed(
        &fixture
            .runtime
            .act_edit(&fixture.path, &rename(), Some(simulated.token))
            .await?,
    )?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// (2) A source path the catalog declares absent appears.
#[tokio::test]
async fn explicit_act_refuses_a_declared_absent_source_that_appears() -> Result<()> {
    explicit_deferred(
        false,
        declared_absent_source_appears,
        Stale {
            cause: WORKSPACE_SOURCES,
            key: Some("workspace:src/missing.rs"),
        },
    )
    .await?;
    explicit_immediate(
        false,
        declared_absent_source_appears,
        Stale {
            cause: WORKSPACE_SOURCES,
            key: Some("workspace:src/missing.rs"),
        },
    )
    .await
}

/// (3) The membership of the declared directory `src` changes.
#[tokio::test]
async fn explicit_act_refuses_a_changed_declared_directory() -> Result<()> {
    explicit_deferred(
        false,
        declared_directory_gains_an_entry,
        Stale {
            cause: WORKSPACE_SOURCES,
            key: Some("workspace:src"),
        },
    )
    .await?;
    explicit_immediate(
        false,
        declared_directory_gains_an_entry,
        Stale {
            cause: WORKSPACE_SOURCES,
            key: Some("workspace:src"),
        },
    )
    .await
}

/// (4) A file of the dependency root changes.
#[tokio::test]
async fn explicit_act_refuses_a_changed_dependency_root_file() -> Result<()> {
    explicit_deferred(false, dependency_root_file_changes, DEPENDENCY_STALE).await?;
    explicit_immediate(false, dependency_root_file_changes, DEPENDENCY_STALE).await
}

/// (5) A file of the std root changes.
#[tokio::test]
async fn explicit_act_refuses_a_changed_std_root_file() -> Result<()> {
    explicit_deferred(true, std_root_file_changes, STD_STALE).await?;
    explicit_immediate(true, std_root_file_changes, STD_STALE).await
}

/// (6) The selected unit input file (the configuration of the explicit plan) changes.
#[tokio::test]
async fn explicit_act_refuses_a_changed_selected_input_file() -> Result<()> {
    explicit_deferred(false, selected_input_file_changes, SELECTED_INPUT_STALE).await?;
    explicit_immediate(false, selected_input_file_changes, SELECTED_INPUT_STALE).await
}

/// (7) Immediate act: a proof-only file changes after compute, before the proof admission.
#[tokio::test]
async fn explicit_immediate_act_refuses_a_proof_only_change_at_the_apply_admission() -> Result<()> {
    explicit_immediate(
        false,
        consumer_uses_target,
        Stale {
            cause: WORKSPACE_SOURCES,
            key: Some("workspace:src/consumer.rs"),
        },
    )
    .await
}

/// (8) Direct `rmc_edit_driver::apply_effects`, no runtime token: effects computed from a session, then a
/// proof-only input changes, then apply.
#[test]
fn explicit_direct_apply_effects_refuses_a_proof_input_changed_after_compute() -> Result<()> {
    let fixture = Explicit::new(false)?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let artifact = fixture.runtime.artifact_root();
    let mut session = fixture.session()?;
    let op = rename();
    let effects = rmc_edit_driver::compute_effects(&mut session, &op)?;
    assert!(effects.proof_required() && effects.proof().is_some());
    let revision = session.rev();
    let change = consumer_uses_target(&fixture)?.made()?;
    let expected = fixture.tree()?;
    let error = rmc_edit_driver::apply_effects(&mut session, artifact, &effects)
        .expect_err("the proof admission refuses");
    Stale {
        cause: WORKSPACE_SOURCES,
        key: Some("workspace:src/consumer.rs"),
    }
    .apply(&op, &error);
    assert_eq!(session.rev(), revision, "the session did not advance");
    fixture.assert_unchanged(&expected)?;
    // The admitted state back: the same effects apply.
    change.restore()?;
    assert!(rmc_edit_driver::apply_effects(&mut session, artifact, &effects)?.applied());
    assert!(fixture.lib()?.contains("pub fn renamed()"));
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    Ok(())
}

/// (9) After staging, before the final check, a proof-only file changes: the staged transaction is
/// aborted (stages, the created directory and the intent are gone) and no source changes.
#[tokio::test]
async fn explicit_final_window_change_aborts_the_staged_transaction() -> Result<()> {
    let processes = NoProcesses::install()?;
    let fixture = Explicit::new(false)?;
    let op = create_inner();
    let before = fixture.tree()?;
    let change = Change::write(
        fixture.path.join("src/lib.rs"),
        "pub mod consumer;\npub fn target() -> u32 { 7 }\n",
    );
    let window = Arc::new(Mutex::new(Vec::new()));
    let (src, seen, hooked) = (fixture.path.join("src"), window.clone(), change.clone());
    let _hook = install_apply_hook(&fixture.path, ApplyHook::BeforeFinalCheck, move || {
        *seen.lock().unwrap_or_else(PoisonError::into_inner) = names(&src);
        hooked
            .make()
            .expect("change a proof input in the final window");
    })?;
    let error = fixture
        .runtime
        .act_edit(&fixture.path, &op, None)
        .await
        .expect_err("the final check refuses");
    Stale {
        cause: WORKSPACE_SOURCES,
        key: Some("workspace:src/lib.rs"),
    }
    .apply(
        &op,
        error
            .downcast_ref::<EditError>()
            .context("an edit-domain refusal")?,
    );
    let seen = window
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        seen.iter().any(|name| name == "consumer")
            && seen.iter().any(|name| name.starts_with(".rmc-txn-")),
        "the final check saw this transaction's stage and created directory: {seen:?}"
    );
    assert!(
        !fixture.path.join("src/consumer").exists(),
        "the created directory is removed"
    );
    assert_eq!(std::fs::read(&change.file)?, change.new, "the hook ran");
    change.restore()?;
    fixture.assert_unchanged(&before)?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// (9b) Review R2 finding 1: in the final window a foreign Rust source appears inside the directory
/// this transaction created (`src/consumer/mod.rs`, a declared absent path). The final check no
/// longer hides the created directory's subtree and refuses; the abort then fails on the foreign
/// entry, and the refusal says manual cleanup may be necessary. After the entry is removed, journal
/// recovery removes the staged transaction and no source changed.
#[tokio::test]
async fn explicit_foreign_file_in_a_created_directory_refuses_at_the_final_check() -> Result<()> {
    let processes = NoProcesses::install()?;
    let fixture = Explicit::new(false)?;
    let op = create_inner();
    let before = fixture.tree()?;
    let foreign = fixture.path.join("src/consumer/mod.rs");
    let written = foreign.clone();
    let _hook = install_apply_hook(&fixture.path, ApplyHook::BeforeFinalCheck, move || {
        std::fs::write(&written, "pub fn foreign() {}\n")
            .expect("a foreign file in the created directory")
    })?;
    let error = fixture
        .runtime
        .act_edit(&fixture.path, &op, None)
        .await
        .expect_err("the final check refuses");
    let edit_error = error
        .downcast_ref::<EditError>()
        .context("an edit-domain refusal")?;
    Stale {
        cause: WORKSPACE_SOURCES,
        key: Some("workspace:src/consumer/mod.rs"),
    }
    .apply(&op, edit_error);
    assert!(
        edit_error.to_string().contains("manual cleanup"),
        "{error:#}"
    );
    assert!(
        names(&fixture.path.join("src/consumer"))
            .iter()
            .any(|name| name.starts_with(".rmc-txn-")),
        "the intent and its stages stay"
    );
    assert!(
        rmc_edit_driver::recover_workspace_journal(
            &fixture.workspace,
            fixture.runtime.artifact_root()
        )
        .is_err(),
        "recovery refuses while the foreign entry stays"
    );
    std::fs::remove_file(&foreign)?;
    assert!(
        rmc_edit_driver::recover_workspace_journal(
            &fixture.workspace,
            fixture.runtime.artifact_root()
        )?,
        "recovery aborts the transaction"
    );
    fixture.assert_unchanged(&before)?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// (10) Positive control, direct apply: the catalog declares the directory `src`; a proof-dependent
/// edit writes `src/consumer.rs` and creates `src/consumer/` inside it. The final check ignores this
/// transaction's own stages and created directory, and the edit applies.
#[test]
fn explicit_catalog_declaring_src_applies_a_module_created_inside_it() -> Result<()> {
    let fixture = Explicit::new(false)?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let mut session = fixture.session()?;
    let op = create_inner();
    let effects = rmc_edit_driver::compute_effects(&mut session, &op)?;
    assert!(effects.proof_required() && effects.proof().is_some());
    let window = Arc::new(Mutex::new(Vec::new()));
    let (src, seen) = (fixture.path.join("src"), window.clone());
    let _hook = install_apply_hook(&fixture.path, ApplyHook::BeforeFinalCheck, move || {
        *seen.lock().unwrap_or_else(PoisonError::into_inner) = names(&src)
    })?;
    assert!(
        rmc_edit_driver::apply_effects(&mut session, fixture.runtime.artifact_root(), &effects)?
            .applied()
    );
    let seen = window
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        seen.iter().any(|name| name == "consumer")
            && seen.iter().any(|name| name.starts_with(".rmc-txn-")),
        "{seen:?}"
    );
    assert!(fixture.path.join("src/consumer/inner.rs").is_file());
    assert!(std::fs::read_to_string(fixture.path.join("src/consumer.rs"))?.contains("mod inner;"));
    assert!(
        fixture
            .tree()?
            .keys()
            .all(|path| !path.contains(".rmc-txn-")),
        "no stage residue"
    );
    assert_no_journal(
        &fixture.runtime,
        &fixture.workspace,
        &fixture.base.join("artifacts"),
    )?;
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    Ok(())
}

/// (10) Positive control, runtime immediate act: a rename staged inside the declared `src` applies.
#[tokio::test]
async fn explicit_catalog_declaring_src_applies_a_rename_staged_inside_it() -> Result<()> {
    let processes = NoProcesses::install()?;
    let fixture = Explicit::new(false)?;
    let window = Arc::new(Mutex::new(Vec::new()));
    let (src, seen) = (fixture.path.join("src"), window.clone());
    let _hook = install_apply_hook(&fixture.path, ApplyHook::BeforeFinalCheck, move || {
        *seen.lock().unwrap_or_else(PoisonError::into_inner) = names(&src)
    })?;
    fixture.assert_renamed(
        &fixture
            .runtime
            .act_edit(&fixture.path, &rename(), None)
            .await?,
    )?;
    let seen = window
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        seen.iter().any(|name| name.starts_with(".rmc-txn-")),
        "the final check saw this transaction's stage: {seen:?}"
    );
    assert!(
        fixture
            .tree()?
            .keys()
            .all(|path| !path.contains(".rmc-txn-")),
        "no stage residue"
    );
    assert_no_journal(
        &fixture.runtime,
        &fixture.workspace,
        &fixture.base.join("artifacts"),
    )?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// (11) Token commitments: a token without a proof digest and a token with a changed digest both
/// refuse a proof-dependent act after the recompute; the genuine token then applies.
#[tokio::test]
async fn explicit_tokens_without_or_with_a_tampered_proof_digest_refuse() -> Result<()> {
    let processes = NoProcesses::install()?;
    let fixture = Explicit::new(false)?;
    let token = fixture
        .runtime
        .simulate_edit(&fixture.path, &rename())
        .await?
        .token;
    let digest = token
        .proof_digest
        .clone()
        .context("a proof-dependent plan commits to its proof")?;
    let tampered = format!(
        "{}{}",
        if digest.starts_with('0') { '1' } else { '0' },
        &digest[1..]
    );
    let expected = fixture.tree()?;
    let graph_before = fixture.current_graph()?;
    for (candidate, refusal) in [
        (
            PlanToken {
                proof_digest: None,
                ..token.clone()
            },
            "token has no proof commitment; re-simulate",
        ),
        (
            PlanToken {
                proof_digest: Some(tampered),
                ..token.clone()
            },
            "proof witness changed since simulate; re-simulate",
        ),
    ] {
        let outcome = fixture
            .runtime
            .act_edit(&fixture.path, &rename(), Some(candidate))
            .await?;
        assert!(
            matches!(&outcome, ActEdit::Refused { reason, .. } if reason == refusal),
            "{outcome:?}"
        );
        assert_eq!(fixture.current_graph()?, graph_before);
        fixture.assert_unchanged(&expected)?;
    }
    fixture.assert_renamed(
        &fixture
            .runtime
            .act_edit(&fixture.path, &rename(), Some(token))
            .await?,
    )?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// (17) Overlays, direct session: after an applied edit the session's snapshot no longer describes
/// its own write, so a proof-dependent edit needs a refresh (RefreshNeeded, no write); the refresh
/// wrapper rebuilds from the recaptured inputs, reopens and applies.
#[test]
fn explicit_own_writes_refuse_a_proof_dependent_edit_until_the_refresh_reopens() -> Result<()> {
    let fixture = Explicit::new(false)?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let artifact = fixture.runtime.artifact_root();
    let mut session = fixture.session()?;
    let body = EditVerb::ModifyBody {
        target: VerbTarget::Qualified("fixture::target".into()),
        replacement_body: "{ 5 }".into(),
    };
    let effects = rmc_edit_driver::compute_effects(&mut session, &body)?;
    assert!(!effects.proof_required(), "modify_body carries no proof");
    assert!(rmc_edit_driver::apply_effects(&mut session, artifact, &effects)?.applied());
    assert!(
        !session.needs_refresh(),
        "no structural change is owed; only the own write"
    );
    let written = fixture.tree()?;
    let op = rename();
    let error = rmc_edit_driver::compute_effects(&mut session, &op)
        .expect_err("a proof over its own write needs a refresh");
    assert!(
        matches!(&error, EditError::RefreshNeeded { message, .. }
        if message.contains("this session wrote an analyzed input since the snapshot was admitted")),
        "{error}"
    );
    fixture.assert_unchanged(&written)?;
    let UnitPlanSource::Explicit(inputs) = &fixture.options.plan_source else {
        anyhow::bail!("an explicit fixture")
    };
    let refreshed = BuildOptions {
        plan_source: UnitPlanSource::Explicit(
            inputs.recapture_workspace_sources(&fixture.workspace)?,
        ),
        ..fixture.options.clone()
    };
    let store = fixture.store()?;
    let mut rebuilds = 0;
    let outcome =
        rmc_runtime::apply_edit_with_refresh(&mut session, artifact, &op, &refreshed, |_root| {
            rebuilds += 1;
            build_and_persist(
                &fixture.workspace,
                &store,
                BuildOptions {
                    force_rebuild: true,
                    ..refreshed.clone()
                },
            )
            .map(|_| ())
        })?;
    assert!(outcome.refreshed && outcome.outcome.applied());
    assert_eq!(rebuilds, 1);
    let text = fixture.lib()?;
    assert!(
        text.contains("pub fn renamed()") && text.contains("{ 5 }"),
        "{text}"
    );
    assert_ne!(
        fixture.current_graph()?,
        fixture.published,
        "the refresh published the rebuilt snapshot"
    );
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    Ok(())
}

// ---- Review R3 (Explicit mode, process-free) ----

const CFG_TEST_LIB: &str =
    "pub fn target() -> u32 { 1 }\n#[cfg(test)]\nmod tests {\n    fn t() { super::target(); }\n}\n";

/// Review R3 finding 1: a catalog with only the workspace unit (cfg complete, no `test` atom) and a
/// `#[cfg(test)]` consumer of `target`. That configuration is not analyzed. P08 recorded
/// `UnanalyzedConfigurations` and applied the rename, leaving the inactive consumer's old call.
/// P09 (09.44, deliberate pin change): the rename's API-change census over the crate finds the
/// consumer in text the build did not analyze, so the rename refuses without writing.
#[tokio::test]
async fn explicit_rename_refuses_an_unanalyzed_cfg_test_consumer() -> Result<()> {
    let processes = NoProcesses::install()?;
    let fixture = Explicit::with_layout(Layout {
        lib: CFG_TEST_LIB,
        sources: Vec::new(),
        directories: Vec::new(),
        discovery: Vec::new(),
        dependency: false,
        std_root: false,
        consumer_unit: false,
    })?;
    let error = fixture
        .runtime
        .simulate_edit(&fixture.path, &rename())
        .await
        .expect_err("the unanalyzed consumer refuses the rename");
    let edit_error = error
        .downcast_ref::<EditError>()
        .context("an edit-domain refusal")?;
    assert!(
        matches!(edit_error, EditError::IncompleteCoverage { .. }),
        "{edit_error:?}"
    );
    assert!(edit_error.to_string().contains(
        "`target` at src/lib.rs:4 is not accounted for by analyzed facts (inside a cfg region the build did not analyze)"), "{edit_error}");
    let error = fixture
        .runtime
        .act_edit(&fixture.path, &rename(), None)
        .await
        .expect_err("an immediate act refuses as well");
    assert!(
        matches!(
            error.downcast_ref::<EditError>(),
            Some(EditError::IncompleteCoverage { .. })
        ),
        "{error:?}"
    );
    assert_eq!(
        fixture.lib()?,
        CFG_TEST_LIB,
        "a refused rename writes nothing"
    );
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// A real configuration change: the workspace unit's cfg set in the catalog file `units.json`.
fn unit_cfg_changes(fixture: &Explicit) -> Result<Change> {
    let file = fixture.path.join("units.json");
    let mut inputs: UnitInputSet = serde_json::from_slice(&std::fs::read(&file)?)?;
    anyhow::ensure!(
        inputs.units[0].id == "fixture" && inputs.units[0].cfg.insert("rmc_p08_probe".to_owned())
    );
    Ok(Change::write(
        file,
        &String::from_utf8(serde_json::to_vec(&inputs)?)?,
    ))
}

/// (6b) Review R3 finding 2b, Explicit: a unit's cfg changes in the catalog. The deferred act is
/// refused by the P05 re-admission (the token's proof refuses the recapture too); the immediate act
/// by the proof admission's recapture.
#[tokio::test]
async fn explicit_act_refuses_a_changed_unit_cfg_in_the_catalog() -> Result<()> {
    explicit_deferred(false, unit_cfg_changes, SELECTED_INPUT_STALE).await?;
    explicit_immediate(false, unit_cfg_changes, SELECTED_INPUT_STALE).await
}

/// A private trait with one implementation in `src/lib.rs`.
const TRAIT_LIB: &str = "pub mod consumer;\npub fn target() -> u32 { 1 }\ntrait Reader {\n    fn read(&self, value: u8);\n}\n\
    pub struct Plain;\nimpl Reader for Plain {\n    fn read(&self, value: u8) {}\n}\n";
/// A module file with another implementation of the trait.
const IMPL_FILE: &str =
    "pub struct Other;\nimpl crate::Reader for Other {\n    fn read(&self, value: u8) {}\n}\n";

/// `modify_signature` with a synchronized trait parameter rename of `Reader::read` (trait sync: the
/// source walk that discharges the inactive-cfg boundary, then the impl-membership proof).
fn trait_sync() -> EditVerb {
    EditVerb::ModifySignature {
        change: SignatureChange::new_parameter_change(
            VerbTarget::Qualified("fixture::Reader::read".into()),
            ParameterChange::SynchronizedTraitRename {
                from: "value".into(),
                to: "input".into(),
            },
            SignatureCallsitePolicy::Refuse,
            CallsiteFill::RefuseIfMissing,
        ),
    }
}

impl Case {
    /// Trait sync on the trait layout. The catalog declares `src/missing.rs` absent but not the
    /// directory `src`, so a new `.rs` file there changes no admitted input.
    fn trait_sync() -> Self {
        let discovery = vec![
            SourceDiscovery::Absent {
                path: "src/consumer/mod.rs".into(),
            },
            SourceDiscovery::Absent {
                path: "src/missing.rs".into(),
            },
        ];
        Self {
            layout: Layout {
                lib: TRAIT_LIB,
                discovery,
                dependency: false,
                ..Layout::standard(false)
            },
            op: trait_sync(),
            applied: "fn read(&self, input: u8);",
        }
    }
}

fn impl_in_declared_absent_file(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(
        fixture.path.join("src/missing.rs"),
        IMPL_FILE,
    ))
}
fn impl_in_new_scanned_file(fixture: &Explicit) -> Result<Change> {
    Ok(Change::write(fixture.path.join("src/impls.rs"), IMPL_FILE))
}

/// The trait-sync walk's `RustTree` listing of `src` (a claim read outside the admitted capture).
const SCANNED_LISTING: Stale = Stale {
    cause: "the proof read of `src` changed",
    key: Some("src"),
};

/// (18) Review R3 finding 2a (row 08.19, absent impl file): trait sync while an impl module file
/// appears. At the declared-absent `src/missing.rs`, a deferred act is refused by the P05
/// re-admission (the token's proof refuses the same change, WorkspaceSources) and an immediate act
/// by the proof admission's recapture. A new `src/impls.rs` in the scanned, undeclared directory
/// changes no admitted input: the proof admission refuses at the claim read of the `src` listing.
#[tokio::test]
async fn explicit_trait_sync_refuses_an_impl_module_file_that_appears() -> Result<()> {
    let absent = || Stale {
        cause: WORKSPACE_SOURCES,
        key: Some("workspace:src/missing.rs"),
    };
    explicit_deferred_case(Case::trait_sync(), impl_in_declared_absent_file, absent()).await?;
    explicit_immediate_case(Case::trait_sync(), impl_in_declared_absent_file, absent()).await?;
    explicit_immediate_case(
        Case::trait_sync(),
        impl_in_new_scanned_file,
        SCANNED_LISTING,
    )
    .await
}

/// (18b) The new `src/impls.rs` before a deferred act: the P05 re-admission passes (no declared input
/// changed); the recompute's source walk reaches the file, which no compilation of the snapshot
/// owns, and refuses before any write; the token's proof refuses at the `src` listing too. With the
/// file removed, the same token applies.
#[tokio::test]
async fn explicit_deferred_trait_sync_refuses_a_new_impl_file_the_catalog_does_not_declare()
-> Result<()> {
    let processes = NoProcesses::install()?;
    let case = Case::trait_sync();
    let fixture = Explicit::with_layout(case.layout)?;
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.path, &case.op)
        .await?;
    let proof = simulated
        .effects
        .proof()
        .context("trait sync is proof-dependent")?
        .clone();
    let validator = fixture.session()?;
    let graph_before = fixture.current_graph()?;
    let change = impl_in_new_scanned_file(&fixture)?.made()?;
    let expected = fixture.tree()?;
    let error = fixture
        .runtime
        .act_edit(&fixture.path, &case.op, Some(simulated.token.clone()))
        .await
        .expect_err("the recompute refuses");
    let edit_error = error
        .downcast_ref::<EditError>()
        .context("an edit-domain refusal")?;
    assert!(
        matches!(edit_error, EditError::SessionApply { source: EditSessionError::SourceEditionUnavailable(path) }
        if path == Path::new("src/impls.rs")),
        "{error:#}"
    );
    SCANNED_LISTING.session(
        &validator
            .validate_proof_read_set(&proof.reads, &CaptureExclusions::none())
            .expect_err("the token's proof refuses the new file"),
    );
    drop(validator);
    assert_eq!(
        fixture.current_graph()?,
        graph_before,
        "no rebuild before the refusal"
    );
    fixture.assert_unchanged(&expected)?;
    change.restore()?;
    fixture.assert_applied(
        &fixture
            .runtime
            .act_edit(&fixture.path, &case.op, Some(simulated.token))
            .await?,
        case.applied,
    )?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

/// (19) Review R3 finding 2d: a claim read outside the admitted capture. The catalog declares `src`
/// (holding the directory `src/consumer`) and `src/consumer/mod.rs` absent, not the module-file
/// candidate `src/consumer/inner.rs` that `create_module` reads absent. That file appears after
/// compute: no admitted input changed, so the proof admission refuses at that claim read
/// (`ProofStaleCause::Read`, as a direct session's validation of the same plan shows).
#[tokio::test]
async fn explicit_immediate_act_refuses_a_changed_claim_read_outside_the_admitted_capture()
-> Result<()> {
    let processes = NoProcesses::install()?;
    let discovery = vec![
        SourceDiscovery::Absent {
            path: "src/consumer/mod.rs".into(),
        },
        SourceDiscovery::Absent {
            path: "src/missing.rs".into(),
        },
        src_directory(&["consumer", "consumer.rs", "lib.rs"]),
    ];
    let fixture = Explicit::with_layout(Layout {
        directories: vec!["src/consumer"],
        discovery,
        ..Layout::standard(false)
    })?;
    let op = create_inner();
    let mut validator = fixture.session()?;
    let proof = rmc_edit_driver::compute_effects(&mut validator, &op)?
        .proof()
        .context("create_module is proof-dependent")?
        .clone();
    let before = fixture.tree()?;
    let change = Change::write(
        fixture.path.join("src/consumer/inner.rs"),
        "pub fn appeared() {}\n",
    );
    let hooked = change.clone();
    let _hook = install_apply_hook(&fixture.path, ApplyHook::BeforeAdmission, move || {
        hooked
            .make()
            .expect("the probed module file appears after compute")
    })?;
    let error = fixture
        .runtime
        .act_edit(&fixture.path, &op, None)
        .await
        .expect_err("the proof admission refuses");
    Stale {
        cause: "the proof read of `src/consumer/inner.rs` changed",
        key: Some("src/consumer/inner.rs"),
    }
    .apply(
        &op,
        error
            .downcast_ref::<EditError>()
            .context("an edit-domain refusal")?,
    );
    assert_eq!(std::fs::read(&change.file)?, change.new, "the hook ran");
    let error = validator
        .validate_proof_read_set(&proof.reads, &CaptureExclusions::none())
        .expect_err("the claim read refuses");
    assert!(
        matches!(&error, EditSessionError::ProofStale { cause: ProofStaleCause::Read(ProofReadKey::Path(path)), .. }
        if matches!(path.root, ProofRoot::Workspace) && path.path == "src/consumer/inner.rs"),
        "{error}"
    );
    drop(validator);
    change.restore()?;
    fixture.assert_unchanged(&before)?;
    assert_eq!(processes.runs(), 0, "explicit mode starts no process");
    Ok(())
}

// ---- Cargo mode (runs `cargo metadata`) ----

const CARGO_TOML: &str =
    "[package]\nname = \"proof_freshness\"\nversion = \"0.0.0\"\nedition = \"2021\"\n";
const CARGO_LIB: &str = "pub fn value() -> i32 { 1 }\n";
/// A bin target of the package: an analyzed input outside the crate of `value`, so no proof of a
/// `value` edit reads it (P09 09.44: the crate census of a `pub` item reads every file of its
/// crate, so a module of the library would be a proof-read file).
const CARGO_OTHER: &str = "fn main() {}\n";
const CARGO_OTHER_PATH: &str = "src/bin/other.rs";
const CARGO_OTHER_USES_VALUE: &str = "fn main() { let _ = proof_freshness::value(); }\n";
const HOST: &str = "the admitted Host inputs changed";

/// A small Cargo package `ws` below a temporary root; the root also holds an empty `.cargo`
/// directory (an inherited-configuration location above the workspace).
struct Cargo {
    _temp: tempfile::TempDir,
    root: PathBuf,
    path: PathBuf,
    workspace: WorkspaceFs,
    runtime: RuntimeState,
    _environment: MutexGuard<'static, ()>,
}

impl Cargo {
    fn new() -> Result<Self> {
        Self::in_parent(None)
    }

    fn new_in_target() -> Result<Self> {
        let target =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/native-proof-freshness");
        std::fs::create_dir_all(&target)?;
        Self::in_parent(Some(&target))
    }

    fn in_parent(parent: Option<&Path>) -> Result<Self> {
        let environment = environment();
        let temp = match parent {
            Some(parent) => tempfile::tempdir_in(parent)?,
            None => tempfile::tempdir()?,
        };
        let root = std::fs::canonicalize(temp.path())?;
        let path = root.join("ws");
        std::fs::create_dir_all(path.join("src"))?;
        std::fs::create_dir(root.join(".cargo"))?;
        std::fs::create_dir(root.join("artifacts"))?;
        let manifest = if parent.is_some() {
            format!("{CARGO_TOML}\n[workspace]\n")
        } else {
            CARGO_TOML.to_owned()
        };
        std::fs::write(path.join("Cargo.toml"), manifest)?;
        std::fs::write(path.join("src/lib.rs"), CARGO_LIB)?;
        std::fs::create_dir_all(path.join("src/bin"))?;
        std::fs::write(path.join(CARGO_OTHER_PATH), CARGO_OTHER)?;
        let workspace = WorkspaceRoot::open(&path)?.handle();
        let runtime =
            RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&root.join("artifacts"))?)?;
        Ok(Self {
            _temp: temp,
            root,
            path,
            workspace,
            runtime,
            _environment: environment,
        })
    }

    fn tree(&self) -> Result<BTreeMap<String, String>> {
        tree(&self.root, "artifacts")
    }

    fn current_graph(&self) -> Result<String> {
        Ok(
            open_current(&self.runtime.workspace_graph_store(&self.workspace)?)?
                .context("a published snapshot")?
                .graph_id()
                .to_owned(),
        )
    }

    fn session(&self) -> Result<EditSession> {
        let store = self.runtime.workspace_graph_store(&self.workspace)?;
        let identity = live_toolchain_identity(&self.workspace)?;
        Ok(EditSession::open_with_toolchain(
            self.workspace.clone(),
            store,
            &identity,
        )?)
    }

    fn lib(&self) -> Result<String> {
        Ok(std::fs::read_to_string(self.path.join("src/lib.rs"))?)
    }
}

fn cargo_rename() -> EditVerb {
    EditVerb::Rename {
        target: VerbTarget::Qualified("proof_freshness::value".into()),
        new_name: "renamed".into(),
    }
}

/// A planning environment variable, removed on drop.
struct PlanningVariable(&'static str);

impl PlanningVariable {
    fn set(name: &'static str, value: &str) -> Self {
        // SAFETY: the Cargo fixture holds `ENVIRONMENT`.
        unsafe { std::env::set_var(name, value) };
        Self(name)
    }
}

impl Drop for PlanningVariable {
    // SAFETY: the Cargo fixture holds `ENVIRONMENT`.
    fn drop(&mut self) {
        unsafe { std::env::remove_var(self.0) }
    }
}

/// Deferred act in Cargo mode after one input change: stateless session admission refuses the stale
/// snapshot without rebuilding or rewriting `Cargo.lock`, and direct proof-read-set validation on a
/// pre-change session reports `cause` and `shown` with no host path or variable name leaked; with
/// the input restored, the same token applies.
async fn cargo_deferred<T>(
    make: impl FnOnce(&Cargo) -> Result<T>,
    restore: impl FnOnce(T) -> Result<()>,
    cause: &str,
    shown: &str,
) -> Result<()> {
    cargo_deferred_with_proof(
        make,
        restore,
        |reason| {
            assert!(
                reason.starts_with("refresh-needed (") && reason.ends_with("; re-simulate"),
                "{reason}"
            );
        },
        Some(|proof_err: &EditSessionError, fixture: &Cargo| {
            let rendered = proof_err.to_string();
            assert!(
                rendered.contains(cause) && rendered.contains(shown),
                "expected `{cause}` and `{shown}` in `{rendered}`"
            );
            assert!(
                !rendered.contains(&*fixture.root.to_string_lossy())
                    && !rendered.contains("RMC_P08"),
                "no host path or variable name reaches the client: {rendered}"
            );
        }),
    )
    .await
}

/// [`cargo_deferred`] with any refusal check; the act never rewrites `Cargo.lock`.
async fn cargo_deferred_refused<T>(
    make: impl FnOnce(&Cargo) -> Result<T>,
    restore: impl FnOnce(T) -> Result<()>,
    refused: impl FnOnce(&str),
) -> Result<()> {
    cargo_deferred_with_proof(
        make,
        restore,
        refused,
        None::<fn(&EditSessionError, &Cargo)>,
    )
    .await
}

async fn cargo_deferred_with_proof<T>(
    make: impl FnOnce(&Cargo) -> Result<T>,
    restore: impl FnOnce(T) -> Result<()>,
    refused: impl FnOnce(&str),
    check_proof: Option<impl FnOnce(&EditSessionError, &Cargo)>,
) -> Result<()> {
    let fixture = Cargo::new()?;
    // Simulate plans the package (`cargo metadata`), publishes a native snapshot and mints a
    // stateless content-addressed token.
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.path, &cargo_rename())
        .await?;
    let proof = simulated
        .effects
        .proof()
        .context("rename is proof-dependent")?
        .clone();
    assert_eq!(
        simulated.token.proof_digest.as_deref(),
        Some(proof.content_digest().as_str())
    );
    for path in [CARGO_OTHER_PATH, "src/extra.rs", "Cargo.toml"] {
        assert!(
            !simulated.token.base_hashes.contains_key(path),
            "{path} is no token baseline: only the proof witnesses it"
        );
    }
    let validator = check_proof
        .is_some()
        .then(|| fixture.session())
        .transpose()?;
    let graph_id = fixture.current_graph()?;
    let changed = make(&fixture)?;
    let expected = fixture.tree()?;
    let lock = std::fs::read(fixture.path.join("Cargo.lock"))?;
    let outcome = fixture
        .runtime
        .act_edit(
            &fixture.path,
            &cargo_rename(),
            Some(simulated.token.clone()),
        )
        .await?;
    let ActEdit::Refused { reason, .. } = &outcome else {
        panic!("expected a refusal: {outcome:?}")
    };
    refused(reason.as_str());
    assert!(
        !reason.contains(&*fixture.root.to_string_lossy()) && !reason.contains("RMC_P08"),
        "no host path or variable name reaches the client: {reason}"
    );
    if let (Some(check), Some(validator)) = (check_proof, validator) {
        let proof_err = validator
            .validate_proof_read_set(&proof.reads, &CaptureExclusions::none())
            .expect_err("the token's proof refuses the changed input");
        check(&proof_err, &fixture);
    }
    assert_eq!(
        std::fs::read(fixture.path.join("Cargo.lock"))?,
        lock,
        "the act does not rewrite Cargo.lock"
    );
    assert_eq!(
        fixture.tree()?,
        expected,
        "no source byte changed and no stage file remains"
    );
    assert_no_journal(
        &fixture.runtime,
        &fixture.workspace,
        &fixture.root.join("artifacts"),
    )?;
    assert_eq!(
        fixture.current_graph()?,
        graph_id,
        "no graph was published before the refusal"
    );
    restore(changed)?;
    let applied = fixture
        .runtime
        .act_edit(&fixture.path, &cargo_rename(), Some(simulated.token))
        .await?;
    assert!(
        matches!(applied, ActEdit::Applied { applied: true, .. }),
        "{applied:?}"
    );
    assert!(fixture.lib()?.contains("pub fn renamed()"));
    Ok(())
}

fn restore(change: Change) -> Result<()> {
    Ok(change.restore()?)
}

/// (12) A proof-only consumer gains a use of the renamed item.
#[tokio::test]
async fn cargo_deferred_act_refuses_a_proof_only_consumer_that_gains_a_use() -> Result<()> {
    cargo_deferred(
        |fixture| Change::write(fixture.path.join(CARGO_OTHER_PATH), CARGO_OTHER_USES_VALUE).made(),
        restore,
        WORKSPACE_SOURCES,
        "(changed: src/bin/other.rs)",
    )
    .await
}

/// (13) A new `.rs` file appears in the crate.
#[tokio::test]
async fn cargo_deferred_act_refuses_a_new_rust_file() -> Result<()> {
    cargo_deferred(
        |fixture| Change::write(fixture.path.join("src/extra.rs"), "pub fn extra() {}\n").made(),
        restore,
        WORKSPACE_SOURCES,
        "(changed: src/extra.rs)",
    )
    .await
}

/// (14) The package manifest changes (configuration); the Cargo plan and toolchain identity do not.
#[tokio::test]
async fn cargo_deferred_act_refuses_a_changed_manifest() -> Result<()> {
    cargo_deferred(
        |fixture| {
            Change::append(
                fixture.path.join("Cargo.toml"),
                "description = \"p08 probe\"\n",
            )?
            .made()
        },
        restore,
        "the admitted Configuration inputs changed",
        "(changed: Cargo.toml)",
    )
    .await
}

/// (15) A planning environment variable (host input) appears.
#[tokio::test]
async fn cargo_deferred_act_refuses_a_changed_planning_environment() -> Result<()> {
    cargo_deferred(
        |_| {
            Ok(PlanningVariable::set(
                "CARGO_TARGET_RMC_P08_PROBE_RUSTFLAGS",
                "--cfg=rmc_p08_probe",
            ))
        },
        |variable| {
            drop(variable);
            Ok(())
        },
        HOST,
        "Host input(s)",
    )
    .await
}

/// (15) An inherited Cargo configuration above the workspace (host input) appears.
#[tokio::test]
async fn cargo_deferred_act_refuses_an_inherited_config_above_the_workspace() -> Result<()> {
    cargo_deferred(
        |fixture| {
            Change::write(
                fixture.root.join(".cargo/config.toml"),
                "[env]\nRMC_P08_PROBE = \"1\"\n",
            )
            .made()
        },
        restore,
        HOST,
        "Host input(s)",
    )
    .await
}

/// (14b) Review R3 finding 2b, Cargo: a manifest change that changes the plan (a default feature,
/// which enables `cfg(feature = "…")`) needs no lock update; the act's read-only probe re-derives a
/// different toolchain identity and refuses before any recompute.
#[tokio::test]
async fn cargo_deferred_act_refuses_a_plan_changing_feature() -> Result<()> {
    cargo_deferred_refused(
        |fixture| {
            Change::append(
                fixture.path.join("Cargo.toml"),
                "\n[features]\ndefault = [\"rmc_p08_probe\"]\nrmc_p08_probe = []\n",
            )?
            .made()
        },
        restore,
        |reason| {
            assert_eq!(
                reason,
                "toolchain identity changed since the snapshot; re-simulate"
            )
        },
    )
    .await
}

/// (14c) Review R3 finding 2c: `Cargo.lock` changes. A comment (the same resolve) passes the locked
/// probe and the proof refuses its Configuration witness; a changed resolve fails the locked probe.
/// The act rewrites neither lock file.
#[tokio::test]
async fn cargo_deferred_act_refuses_a_changed_lock_file_without_rewriting_it() -> Result<()> {
    cargo_deferred(
        |fixture| Change::append(fixture.path.join("Cargo.lock"), "# rmc p08 probe\n")?.made(),
        restore,
        "the admitted Configuration inputs changed",
        "(changed: Cargo.lock)",
    )
    .await?;
    cargo_deferred_refused(
        |fixture| {
            let file = fixture.path.join("Cargo.lock");
            let text = std::fs::read_to_string(&file)?;
            anyhow::ensure!(text.contains("version = \"0.0.0\""), "{text}");
            Change::write(
                file,
                &text.replace("version = \"0.0.0\"", "version = \"0.0.1\""),
            )
            .made()
        },
        restore,
        |reason| assert_eq!(reason, "live toolchain identity unavailable; re-simulate"),
    )
    .await
}

/// (8, Cargo) Review R3 finding 2e: direct `rmc_edit_driver::apply_effects` on a Cargo snapshot. Effects
/// computed on a session opened like the runtime's warm session; a proof-only file changes; apply
/// refuses the stale proof with no write; after the restore the same effects apply.
#[test]
fn cargo_direct_apply_effects_refuses_a_proof_input_changed_after_compute() -> Result<()> {
    let fixture = Cargo::new()?;
    let store = fixture.runtime.workspace_graph_store(&fixture.workspace)?;
    let published =
        build_and_persist(&fixture.workspace, &store, BuildOptions::legacy_cargo())?.graph_id;
    let artifact = fixture.runtime.artifact_root();
    let mut session = EditSession::open_with_toolchain(
        fixture.workspace.clone(),
        store,
        &live_toolchain_identity(&fixture.workspace)?,
    )?;
    let op = cargo_rename();
    let effects = rmc_edit_driver::compute_effects(&mut session, &op)?;
    assert!(effects.proof_required() && effects.proof().is_some());
    let revision = session.rev();
    let change =
        Change::write(fixture.path.join(CARGO_OTHER_PATH), CARGO_OTHER_USES_VALUE).made()?;
    let expected = fixture.tree()?;
    let error = rmc_edit_driver::apply_effects(&mut session, artifact, &effects)
        .expect_err("the proof admission refuses");
    Stale {
        cause: WORKSPACE_SOURCES,
        key: Some("src/bin/other.rs"),
    }
    .apply(&op, &error);
    assert_eq!(session.rev(), revision, "the session did not advance");
    assert_eq!(
        fixture.tree()?,
        expected,
        "no source byte changed and no stage file remains"
    );
    assert_no_journal(
        &fixture.runtime,
        &fixture.workspace,
        &fixture.root.join("artifacts"),
    )?;
    assert_eq!(
        fixture.current_graph()?,
        published,
        "no graph was published"
    );
    change.restore()?;
    assert!(rmc_edit_driver::apply_effects(&mut session, artifact, &effects)?.applied());
    assert!(fixture.lib()?.contains("pub fn renamed()"));
    Ok(())
}

/// (16) Positive control: a fresh deferred proof-dependent act applies.
#[tokio::test]
async fn cargo_fresh_deferred_proof_dependent_act_applies() -> Result<()> {
    let fixture = Cargo::new()?;
    let simulated = fixture
        .runtime
        .simulate_edit(&fixture.path, &cargo_rename())
        .await?;
    assert!(simulated.token.proof_digest.is_some());
    let outcome = fixture
        .runtime
        .act_edit(&fixture.path, &cargo_rename(), Some(simulated.token))
        .await?;
    assert!(
        matches!(outcome, ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert!(fixture.lib()?.contains("pub fn renamed()"));
    assert_eq!(
        std::fs::read_to_string(fixture.path.join(CARGO_OTHER_PATH))?,
        CARGO_OTHER
    );
    Ok(())
}

/// (17) Overlays in Cargo mode, direct session and `apply_edit_with_refresh`.
#[test]
fn cargo_own_writes_refuse_a_proof_dependent_edit_until_apply_edit_with_refresh_reopens()
-> Result<()> {
    let fixture = Cargo::new_in_target()?;
    let store = fixture.runtime.workspace_graph_store(&fixture.workspace)?;
    let published =
        build_and_persist(&fixture.workspace, &store, BuildOptions::legacy_cargo())?.graph_id;
    let artifact = fixture.runtime.artifact_root();
    let mut session = EditSession::open_with_toolchain(
        fixture.workspace.clone(),
        store.clone(),
        &live_toolchain_identity(&fixture.workspace)?,
    )?;
    let body = EditVerb::ModifyBody {
        target: VerbTarget::Qualified("proof_freshness::value".into()),
        replacement_body: "{ 5 }".into(),
    };
    let effects = rmc_edit_driver::compute_effects(&mut session, &body)?;
    assert!(!effects.proof_required(), "modify_body carries no proof");
    assert!(rmc_edit_driver::apply_effects(&mut session, artifact, &effects)?.applied());
    assert!(
        !session.needs_refresh(),
        "no structural change is owed; only the own write"
    );
    let written = fixture.tree()?;
    let op = cargo_rename();
    let error = rmc_edit_driver::compute_effects(&mut session, &op)
        .expect_err("a proof over its own write needs a refresh");
    assert!(
        matches!(&error, EditError::RefreshNeeded { message, .. }
        if message.contains("this session wrote an analyzed input since the snapshot was admitted")),
        "{error}"
    );
    assert_eq!(fixture.tree()?, written, "the refused plan wrote nothing");
    assert_eq!(fixture.current_graph()?, published);
    let mut rebuilds = 0;
    let outcome = rmc_runtime::apply_edit_with_refresh(
        &mut session,
        artifact,
        &op,
        &BuildOptions::legacy_cargo(),
        |_root| {
            rebuilds += 1;
            build_and_persist(
                &fixture.workspace,
                &store,
                BuildOptions {
                    force_rebuild: true,
                    ..BuildOptions::legacy_cargo()
                },
            )
            .map(|_| ())
        },
    )?;
    assert!(outcome.refreshed && outcome.outcome.applied());
    assert_eq!(rebuilds, 1);
    let text = fixture.lib()?;
    assert!(
        text.contains("pub fn renamed()") && text.contains("{ 5 }"),
        "{text}"
    );
    assert_no_journal(
        &fixture.runtime,
        &fixture.workspace,
        &fixture.root.join("artifacts"),
    )?;
    Ok(())
}
