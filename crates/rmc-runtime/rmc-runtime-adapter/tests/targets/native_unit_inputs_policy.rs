//! P11 S5a: the host build-input policy resolves explicit unit inputs per workspace, without a prior build and
//! without any process; missing or structurally changed inputs are the typed setup result.
// rmc-boundary: legacy-cargo
use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "rust-edit")]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::Result;
use sha2::{Digest, Sha256};

use rmc_graph_build::BuildOptions;
use rmc_graph_build::native::{CompilationDomain, PlanningProcessObserver};
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceDiscovery, SourceOwnership,
    SourceRootInput, UnitInputSet, UnitInputs,
};
#[cfg(feature = "rust-edit")]
use rmc_graph_build::{NativeFactScope, UnitPlanSource};
use rmc_graph_store::open_current;
#[cfg(feature = "rust-edit")]
use rmc_runtime::{ActEdit, SetupRequired};
use rmc_runtime::{BuildInputPolicy, RuntimeState, SetupReason};
use rmc_workspace_fs::{ArtifactRoot, WorkspaceFs, WorkspaceRoot};

const LIB: &str = "pub mod util;\npub fn value() -> u32 { 1 }\n";
const UTIL: &str = "pub fn helper() -> u32 { 1 }\n";

fn digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn inputs(workspace: &Path, lib: &str, util: &str) -> UnitInputSet {
    inputs_probing(
        workspace,
        lib,
        util,
        vec![SourceDiscovery::Absent {
            path: "src/util/mod.rs".into(),
        }],
    )
}

fn inputs_probing(
    workspace: &Path,
    lib: &str,
    util: &str,
    discovery: Vec<SourceDiscovery>,
) -> UnitInputSet {
    UnitInputSet {
        schema: 1,
        producer: ProducerIdentity {
            producer: "unit-inputs-policy-test".into(),
            compiler: "supplied-compiler-v1".into(),
            bridge: "supplied-bridge-v1".into(),
        },
        host_triple: "x86_64-unknown-linux-gnu".into(),
        target_triple: "x86_64-unknown-linux-gnu".into(),
        source_roots: vec![SourceRootInput {
            id: "workspace".into(),
            path: workspace.display().to_string(),
            ownership: SourceOwnership::Workspace,
        }],
        units: vec![UnitInputs {
            external_aliases: Default::default(),
            cfg_profile: None,
            external_names: Default::default(),
            id: "fixture-lib".into(),
            package_id: "fixture@1".into(),
            package_name: "fixture".into(),
            crate_name: "fixture".into(),
            target_name: "fixture".into(),
            target_kind: "lib".into(),
            source_root: "workspace".into(),
            root: "src/lib.rs".into(),
            edition: "2021".into(),
            target_triple: "x86_64-unknown-linux-gnu".into(),
            domain: CompilationDomain::Target,
            cfg: BTreeSet::new(),
            cfg_completeness: InputCompleteness::Complete,
            features: BTreeSet::new(),
            check_cfg: BTreeSet::new(),
            semantic_options: BTreeMap::new(),
            dependency_aliases: BTreeMap::new(),
            sources: BTreeMap::from([
                ("src/lib.rs".into(), digest(lib)),
                ("src/util.rs".into(), digest(util)),
            ]),
            discovery,
            generated: GeneratedInputs {
                completeness: InputCompleteness::Complete,
                ..Default::default()
            },
        }],
        declared_digest: None,
        cfg_profiles: Default::default(),
        external_packages: Default::default(),
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    workspace_path: PathBuf,
    artifacts: PathBuf,
    inputs_dir: PathBuf,
    workspace: WorkspaceFs,
}

impl Fixture {
    /// A workspace with no Cargo.toml, and a captured file at `<inputs_dir>/<workspace key>.json`.
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let base = std::fs::canonicalize(temp.path())?;
        let (workspace_path, artifacts, inputs_dir) = (
            base.join("workspace"),
            base.join("artifacts"),
            base.join("inputs"),
        );
        std::fs::create_dir_all(workspace_path.join("src"))?;
        std::fs::create_dir(&artifacts)?;
        std::fs::create_dir(&inputs_dir)?;
        std::fs::write(workspace_path.join("src/lib.rs"), LIB)?;
        std::fs::write(workspace_path.join("src/util.rs"), UTIL)?;
        let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
        let fixture = Self {
            _temp: temp,
            workspace_path,
            artifacts,
            inputs_dir,
            workspace,
        };
        std::fs::write(
            fixture.inputs_file(),
            serde_json::to_vec(&inputs(&fixture.workspace_path, LIB, UTIL))?,
        )?;
        Ok(fixture)
    }
    /// `<workspace key>.json`: the graph store's per-workspace layout key, a digest of the root identity.
    fn inputs_file(&self) -> PathBuf {
        self.inputs_dir.join(format!(
            "{}.json",
            rmc_graph_store::workspace_layout_key(self.workspace.identity())
        ))
    }
    fn runtime(&self, policy: BuildInputPolicy) -> Result<RuntimeState> {
        RuntimeState::standalone_with_input_policy(ArtifactRoot::open(&self.artifacts)?, policy)
    }
    fn directory_runtime(&self) -> Result<RuntimeState> {
        self.runtime(BuildInputPolicy::UnitInputs(Some(self.inputs_dir.clone())))
    }
    #[cfg(feature = "rust-edit")]
    fn op() -> rmc_edit_driver::EditVerb {
        rmc_edit_driver::EditVerb::ModifyBody {
            target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
            replacement_body: "{ 2 }".into(),
        }
    }
    fn build(&self, runtime: &RuntimeState, force: bool) -> Result<rmc_graph_build::BuildResult> {
        let options = BuildOptions {
            force_rebuild: force,
            ..runtime.build_options_for(&self.workspace)?
        };
        runtime.build_graph_snapshot(&self.workspace, options)
    }
}

#[cfg(feature = "rust-edit")]
fn setup(error: &anyhow::Error) -> &SetupRequired {
    error
        .downcast_ref::<SetupRequired>()
        .unwrap_or_else(|| panic!("not the typed setup result: {error:#}"))
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn policy_inputs_serve_check_simulate_and_act_after_a_restart_without_a_prior_build_or_a_process()
-> Result<()> {
    let fixture = Fixture::new()?;
    let first = fixture.directory_runtime()?;
    let built = fixture.build(&first, false)?;
    assert!(!built.reused);
    drop(first);
    // A new process: no build ran in it, no per-workspace options exist, and the parameter-free policy resolves them.
    let restarted = fixture.directory_runtime()?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let options = restarted.build_options_for(&fixture.workspace)?;
    assert!(matches!(options.plan_source, UnitPlanSource::Explicit(_)));
    let witness = options
        .input_file_witness
        .as_ref()
        .expect("the policy file is witnessed");
    assert!(
        witness.absolute && witness.path == fixture.inputs_file(),
        "{witness:?}"
    );
    assert!(
        fixture.build(&restarted, false)?.reused,
        "the same inputs reuse the snapshot"
    );
    restarted
        .check_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    restarted
        .simulate_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    let acted = restarted
        .act_edit(&fixture.workspace_path, &Fixture::op(), None)
        .await?;
    // A rejected spawn or a failed refresh after the apply is only a warning: there must be none, and the graph must be fresh.
    let ActEdit::Applied {
        applied: true,
        warnings,
        freshness,
        ..
    } = &acted
    else {
        panic!("{acted:?}")
    };
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(
        !freshness.graph.needed || freshness.graph.succeeded,
        "{freshness:?}"
    );
    assert!(std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?.contains("{ 2 }"));
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    let store = restarted.workspace_graph_store(&fixture.workspace)?;
    assert!(open_current(&store)?.is_some());
    // Fresh: the published snapshot admits the edited sources and the same inputs without a rebuild.
    assert!(
        fixture.build(&restarted, false)?.reused,
        "the snapshot after the act is current"
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn missing_inputs_are_the_typed_setup_result_from_every_entry_without_a_process_or_write()
-> Result<()> {
    let fixture = Fixture::new()?;
    std::fs::remove_file(fixture.inputs_file())?;
    // `standalone` is unconfigured: the default directory under the artifact root is empty.
    let runtime = RuntimeState::standalone(ArtifactRoot::open(&fixture.artifacts)?)?;
    let expected = std::fs::canonicalize(&fixture.artifacts)?
        .join("unit-inputs")
        .join(fixture.inputs_file().file_name().expect("file name"));
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let op = Fixture::op();
    let target = rmc_edit_driver::VerbTarget::Qualified("fixture::value".into());
    let errors = [
        (
            "build_options_for",
            runtime
                .build_options_for(&fixture.workspace)
                .map(|_| ())
                .map_err(anyhow::Error::new)
                .unwrap_err(),
        ),
        (
            "check_edit",
            runtime
                .check_edit(&fixture.workspace_path, &op)
                .await
                .unwrap_err(),
        ),
        (
            "simulate_edit",
            runtime
                .simulate_edit(&fixture.workspace_path, &op)
                .await
                .unwrap_err(),
        ),
        (
            "act_edit",
            runtime
                .act_edit(&fixture.workspace_path, &op, None)
                .await
                .unwrap_err(),
        ),
        (
            "discover_delete_cascade",
            runtime
                .discover_delete_cascade(&fixture.workspace_path, &target, Default::default())
                .await
                .unwrap_err(),
        ),
    ];
    for (name, error) in &errors {
        let setup = setup(error);
        assert_eq!(setup.reason, SetupReason::MissingInputs, "{name}");
        assert_eq!(setup.expected_path, expected, "{name}");
        assert_eq!(
            setup.capture_command(),
            format!(
                "rmc-input-capture --workspace {} --output {}",
                fixture.workspace_path.display(),
                expected.display()
            ),
            "{name}"
        );
    }
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?,
        LIB,
        "no source write"
    );
    assert!(
        rmc_graph_store::current_graph_id(&runtime.workspace_graph_store(&fixture.workspace)?)?
            .is_none(),
        "no store write"
    );
    // A file dropped at the expected path is picked up by the very next call: nothing was cached.
    std::fs::create_dir(expected.parent().expect("inputs directory"))?;
    std::fs::write(
        &expected,
        serde_json::to_vec(&inputs(&fixture.workspace_path, LIB, UTIL))?,
    )?;
    assert!(matches!(
        runtime.build_options_for(&fixture.workspace)?.plan_source,
        UnitPlanSource::Explicit(_)
    ));
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn content_edits_between_builds_are_recaptured_silently_and_the_file_stays_as_captured()
-> Result<()> {
    let fixture = Fixture::new()?;
    let runtime = fixture.directory_runtime()?;
    let first = fixture.build(&runtime, false)?;
    let captured = std::fs::read(fixture.inputs_file())?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    std::fs::write(
        fixture.workspace_path.join("src/util.rs"),
        "pub fn helper() -> u32 { 2 }\n",
    )?;
    let options = runtime.build_options_for(&fixture.workspace)?;
    let UnitPlanSource::Explicit(set) = &options.plan_source else {
        panic!("explicit inputs")
    };
    assert_eq!(
        set.units[0].sources["src/util.rs"],
        digest("pub fn helper() -> u32 { 2 }\n"),
        "the new content hash is recaptured"
    );
    let second = fixture.build(&runtime, false)?;
    assert!(
        !second.reused && second.graph_id != first.graph_id,
        "the edited source is a new graph"
    );
    runtime
        .check_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    assert_eq!(
        std::fs::read(fixture.inputs_file())?,
        captured,
        "the captured file is never rewritten"
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn a_deleted_listed_file_or_an_appearing_declared_probe_asks_for_a_new_capture() -> Result<()>
{
    let fixture = Fixture::new()?;
    let runtime = fixture.directory_runtime()?;
    fixture.build(&runtime, false)?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let reason = |runtime: &RuntimeState| {
        runtime
            .build_options_for(&fixture.workspace)
            .map(|_| ())
            .unwrap_err()
    };
    // A declared negative probe now present.
    std::fs::create_dir(fixture.workspace_path.join("src/util"))?;
    std::fs::write(
        fixture.workspace_path.join("src/util/mod.rs"),
        "pub fn other() {}\n",
    )?;
    let appeared = reason(&runtime);
    assert!(
        matches!(&appeared.reason, SetupReason::SourcesChanged(detail) if detail.contains("src/util/mod.rs")),
        "{appeared}"
    );
    std::fs::remove_dir_all(fixture.workspace_path.join("src/util"))?;
    assert!(
        runtime.build_options_for(&fixture.workspace).is_ok(),
        "the probe is absent again"
    );
    // A listed source deleted.
    std::fs::remove_file(fixture.workspace_path.join("src/util.rs"))?;
    let deleted = reason(&runtime);
    assert!(
        matches!(deleted.reason, SetupReason::SourcesChanged(_)),
        "{deleted}"
    );
    assert_eq!(deleted.reason.code(), "sources_changed");
    assert_eq!(deleted.expected_path, fixture.inputs_file());
    assert!(
        deleted
            .capture_command()
            .starts_with("rmc-input-capture --workspace "),
        "{}",
        deleted.capture_command()
    );
    // Every entry answers with the same typed result, and nothing ran or wrote.
    for error in [
        runtime
            .check_edit(&fixture.workspace_path, &Fixture::op())
            .await
            .unwrap_err(),
        runtime
            .simulate_edit(&fixture.workspace_path, &Fixture::op())
            .await
            .unwrap_err(),
        runtime
            .act_edit(&fixture.workspace_path, &Fixture::op(), None)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(setup(&error).reason, SetupReason::SourcesChanged(_)),
            "{error:#}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?,
        LIB
    );
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    Ok(())
}

#[test]
fn an_unreadable_or_foreign_input_file_is_an_invalid_inputs_setup_result() -> Result<()> {
    let fixture = Fixture::new()?;
    let runtime = fixture.directory_runtime()?;
    std::fs::write(fixture.inputs_file(), b"{ not json")?;
    let garbled = runtime.build_options_for(&fixture.workspace).unwrap_err();
    assert!(
        matches!(garbled.reason, SetupReason::InvalidInputs(_)),
        "{garbled}"
    );
    std::fs::write(
        fixture.inputs_file(),
        serde_json::to_vec(&inputs(Path::new("/elsewhere/workspace"), LIB, UTIL))?,
    )?;
    let foreign = runtime.build_options_for(&fixture.workspace).unwrap_err();
    assert!(
        matches!(&foreign.reason, SetupReason::InvalidInputs(detail) if detail.contains("/elsewhere/workspace")),
        "{foreign}"
    );
    Ok(())
}

#[test]
fn a_forced_build_switches_the_planning_mode_and_other_builds_name_the_switch() -> Result<()> {
    let fixture = Fixture::new()?;
    let explicit = fixture.directory_runtime()?;
    fixture.build(&explicit, false)?;
    let legacy = RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&fixture.artifacts)?)?;
    let refused = legacy
        .build_graph_snapshot(&fixture.workspace, BuildOptions::legacy_cargo())
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains(rmc_runtime::EXPLICIT_RUNTIME_OPTIONS_REQUIRED),
        "{refused:#}"
    );
    assert!(rmc_runtime::EXPLICIT_RUNTIME_OPTIONS_REQUIRED.contains("force_rebuild"));
    // The forced legacy build passes the mode guard; this fixture has no Cargo.toml, so the legacy planner itself
    // refuses it, and the explicit snapshot stays published.
    let current = open_current(&legacy.workspace_graph_store(&fixture.workspace)?)?
        .expect("explicit snapshot")
        .graph_id()
        .to_owned();
    let forced = legacy
        .build_graph_snapshot(
            &fixture.workspace,
            BuildOptions {
                force_rebuild: true,
                ..BuildOptions::legacy_cargo()
            },
        )
        .unwrap_err();
    assert!(
        !format!("{forced:#}").contains(rmc_runtime::EXPLICIT_RUNTIME_OPTIONS_REQUIRED),
        "{forced:#}"
    );
    assert_eq!(
        open_current(&legacy.workspace_graph_store(&fixture.workspace)?)?
            .expect("preserved")
            .graph_id(),
        current
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
fn current_scope(runtime: &RuntimeState, workspace: &WorkspaceFs) -> Result<String> {
    let store = runtime.workspace_graph_store(workspace)?;
    Ok(open_current(&store)?
        .expect("a published snapshot")
        .manifest()
        .explicit_inputs
        .as_ref()
        .expect("explicit catalog")
        .fact_scope
        .clone())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn a_restart_keeps_the_dependency_fact_scope_of_the_current_snapshot() -> Result<()> {
    let fixture = Fixture::new()?;
    let first = fixture.directory_runtime()?;
    let options = BuildOptions {
        fact_scope: NativeFactScope::WorkspaceAndDependencies,
        ..first.build_options_for(&fixture.workspace)?
    };
    let built = first.build_graph_snapshot(&fixture.workspace, options)?;
    assert_eq!(
        current_scope(&first, &fixture.workspace)?,
        "workspace-and-dependencies"
    );
    drop(first);
    // No build ran in this process: the scope is not in memory, it comes from the snapshot's catalog.
    let restarted = fixture.directory_runtime()?;
    assert_eq!(
        restarted.build_options_for(&fixture.workspace)?.fact_scope,
        NativeFactScope::WorkspaceAndDependencies
    );
    let reused = fixture.build(&restarted, false)?;
    assert!(
        reused.reused && reused.graph_id == built.graph_id,
        "a workspace-only rebuild would have replaced the snapshot"
    );
    restarted
        .check_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    restarted
        .simulate_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    let acted = restarted
        .act_edit(&fixture.workspace_path, &Fixture::op(), None)
        .await?;
    let ActEdit::Applied {
        applied: true,
        warnings,
        ..
    } = &acted
    else {
        panic!("{acted:?}")
    };
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        current_scope(&restarted, &fixture.workspace)?,
        "workspace-and-dependencies",
        "the refresh after the act kept the scope"
    );
    // The default scope stays the default: a workspace-only snapshot after a restart is workspace-only.
    let other = Fixture::new()?;
    let runtime = other.directory_runtime()?;
    other.build(&runtime, false)?;
    drop(runtime);
    assert_eq!(
        other
            .directory_runtime()?
            .build_options_for(&other.workspace)?
            .fact_scope,
        NativeFactScope::WorkspaceOnly
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn a_moved_configuration_file_keeps_the_snapshot_admissible_and_the_graph_id() -> Result<()> {
    let fixture = Fixture::new()?;
    let first_path = fixture.inputs_dir.join("one.json");
    std::fs::rename(fixture.inputs_file(), &first_path)?;
    let first = fixture.runtime(BuildInputPolicy::UnitInputs(Some(first_path.clone())))?;
    let built = fixture.build(&first, false)?;
    let recorded = |runtime: &RuntimeState| -> Result<PathBuf> {
        let store = runtime.workspace_graph_store(&fixture.workspace)?;
        let file = open_current(&store)?
            .expect("snapshot")
            .manifest()
            .explicit_inputs
            .as_ref()
            .and_then(|catalog| catalog.selected_input_file.clone())
            .expect("witnessed file");
        Ok(file.path)
    };
    assert_eq!(recorded(&first)?, first_path);
    drop(first);
    // The configuration moves the file (same content): the next server starts with the new path.
    let second_path = fixture.inputs_dir.join("two.json");
    std::fs::rename(&first_path, &second_path)?;
    let moved = fixture.runtime(BuildInputPolicy::UnitInputs(Some(second_path.clone())))?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    assert_eq!(
        moved
            .build_options_for(&fixture.workspace)?
            .input_file_witness
            .expect("witness")
            .path,
        second_path
    );
    let reused = fixture.build(&moved, false)?;
    assert!(
        reused.reused && reused.graph_id == built.graph_id,
        "same content at another place is the same snapshot"
    );
    moved
        .check_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    moved
        .simulate_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    let acted = moved
        .act_edit(&fixture.workspace_path, &Fixture::op(), None)
        .await?;
    let ActEdit::Applied {
        applied: true,
        warnings,
        ..
    } = &acted
    else {
        panic!("{acted:?}")
    };
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!((observer.attempts(), store_guard.attempts()), (0, 0));
    assert!(fixture.build(&moved, false)?.reused);
    // A changed file at the new place is refused by name at every session entry; a build reads the new content instead.
    let mut edited = inputs(
        &fixture.workspace_path,
        &std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?,
        UTIL,
    );
    edited.producer.producer = "unit-inputs-policy-test-edited".into();
    std::fs::write(&second_path, serde_json::to_vec(&edited)?)?;
    let stale = moved
        .check_edit(&fixture.workspace_path, &Fixture::op())
        .await
        .unwrap_err();
    assert!(
        format!("{stale:#}").contains("selected unit input file changed")
            && format!("{stale:#}").contains("two.json"),
        "{stale:#}"
    );
    let rebuilt = fixture.build(&moved, false)?;
    assert!(!rebuilt.reused, "the new content is a new snapshot");
    moved
        .check_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    Ok(())
}

#[test]
fn the_same_inputs_read_from_two_paths_are_one_graph_id() -> Result<()> {
    let fixture = Fixture::new()?;
    let other_artifacts = fixture.artifacts.with_file_name("artifacts-two");
    std::fs::create_dir(&other_artifacts)?;
    let (one, two) = (
        fixture.inputs_dir.join("one.json"),
        fixture.inputs_dir.join("nested-two.json"),
    );
    std::fs::copy(fixture.inputs_file(), &one)?;
    std::fs::copy(fixture.inputs_file(), &two)?;
    let first = fixture.runtime(BuildInputPolicy::UnitInputs(Some(one)))?;
    let second = RuntimeState::standalone_with_input_policy(
        ArtifactRoot::open(&other_artifacts)?,
        BuildInputPolicy::UnitInputs(Some(two)),
    )?;
    let (a, b) = (
        fixture.build(&first, false)?,
        fixture.build(&second, false)?,
    );
    assert!(!a.reused && !b.reused, "two independent artifact roots");
    assert_eq!(
        a.graph_id, b.graph_id,
        "the input file's path is not part of the graph id"
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn directory_listing_and_probe_disappearance_ask_for_a_new_capture_and_faults_are_invalid_inputs()
-> Result<()> {
    let fixture = Fixture::new()?;
    let src = fixture.workspace_path.join("src");
    std::fs::create_dir(fixture.workspace_path.join("notes"))?;
    std::fs::write(
        fixture.workspace_path.join("notes/marker.rs"),
        "// marker\n",
    )?;
    let marker_hash = digest("// marker\n");
    let probes = vec![
        SourceDiscovery::Absent {
            path: "src/util/mod.rs".into(),
        },
        SourceDiscovery::Directory {
            path: "src".into(),
            names: BTreeSet::from(["lib.rs".to_owned(), "util.rs".to_owned()]),
        },
        SourceDiscovery::File {
            path: "notes/marker.rs".into(),
            hash: marker_hash,
        },
    ];
    std::fs::write(
        fixture.inputs_file(),
        serde_json::to_vec(&inputs_probing(&fixture.workspace_path, LIB, UTIL, probes))?,
    )?;
    let runtime = fixture.directory_runtime()?;
    let reason = || {
        runtime
            .build_options_for(&fixture.workspace)
            .map(|_| ())
            .unwrap_err()
    };
    assert!(
        runtime.build_options_for(&fixture.workspace).is_ok(),
        "the captured state resolves"
    );
    // A content edit of the marker probe is not structural.
    std::fs::write(
        fixture.workspace_path.join("notes/marker.rs"),
        "// edited\n",
    )?;
    assert!(runtime.build_options_for(&fixture.workspace).is_ok());
    // A new file in a probed directory changes the listing.
    std::fs::write(src.join("extra.txt"), "x")?;
    let listing = reason();
    assert!(
        matches!(&listing.reason, SetupReason::SourcesChanged(detail) if detail.contains("the listing of src changed")),
        "{listing}"
    );
    std::fs::remove_file(src.join("extra.txt"))?;
    assert!(runtime.build_options_for(&fixture.workspace).is_ok());
    // A present probe file disappears.
    std::fs::remove_file(fixture.workspace_path.join("notes/marker.rs"))?;
    let gone = reason();
    assert!(
        matches!(&gone.reason, SetupReason::SourcesChanged(detail) if detail.contains("notes/marker.rs disappeared")),
        "{gone}"
    );
    std::fs::write(
        fixture.workspace_path.join("notes/marker.rs"),
        "// marker\n",
    )?;
    assert!(runtime.build_options_for(&fixture.workspace).is_ok());
    // Faults of the host are not a reason for a new capture: a listed source that is not a file, a name that is not UTF-8.
    std::fs::remove_file(src.join("util.rs"))?;
    std::fs::create_dir(src.join("util.rs"))?;
    let unreadable = reason();
    assert!(
        matches!(&unreadable.reason, SetupReason::InvalidInputs(detail) if detail.contains("re-read the workspace sources")),
        "{unreadable}"
    );
    std::fs::remove_dir(src.join("util.rs"))?;
    std::fs::write(src.join("util.rs"), UTIL)?;
    assert!(runtime.build_options_for(&fixture.workspace).is_ok());
    std::fs::write(src.join(std::ffi::OsStr::from_bytes(b"bad-\xff.rs")), "")?;
    let non_utf8 = reason();
    assert!(
        matches!(&non_utf8.reason, SetupReason::InvalidInputs(detail) if detail.contains("not UTF-8")),
        "{non_utf8}"
    );
    // The same typed results reach every entry.
    for error in [
        runtime
            .check_edit(&fixture.workspace_path, &Fixture::op())
            .await
            .unwrap_err(),
        runtime
            .act_edit(&fixture.workspace_path, &Fixture::op(), None)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(setup(&error).reason, SetupReason::InvalidInputs(_)),
            "{error:#}"
        );
    }
    Ok(())
}

const PACKAGE: &str = "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
const PACKAGE_LOCK: &str = "# This file is automatically @generated by Cargo.\n# It is not intended for manual editing.\nversion = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n";

fn planning_mode(
    runtime: &RuntimeState,
    workspace: &WorkspaceFs,
) -> Result<rmc_graph_store::PlanningMode> {
    Ok(open_current(&runtime.workspace_graph_store(workspace)?)?
        .expect("a published snapshot")
        .manifest()
        .planning_mode)
}

#[test]
fn a_forced_build_completes_the_mode_switch_in_both_directions() -> Result<()> {
    use rmc_graph_store::PlanningMode::{ExplicitInputs, LegacyCargo};
    let fixture = Fixture::new()?;
    // A real Cargo package with no dependencies: the legacy planner can plan it offline.
    std::fs::write(fixture.workspace_path.join("Cargo.toml"), PACKAGE)?;
    std::fs::write(fixture.workspace_path.join("Cargo.lock"), PACKAGE_LOCK)?;
    let explicit = fixture.directory_runtime()?;
    let legacy = RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&fixture.artifacts)?)?;
    let first = fixture.build(&explicit, false)?;
    assert_eq!(
        planning_mode(&explicit, &fixture.workspace)?,
        ExplicitInputs
    );
    // Without `force_rebuild` the other mode is refused, and the refusal names the way out.
    let refused = legacy
        .build_graph_snapshot(&fixture.workspace, BuildOptions::legacy_cargo())
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains(rmc_runtime::EXPLICIT_RUNTIME_OPTIONS_REQUIRED),
        "{refused:#}"
    );
    assert_eq!(
        planning_mode(&legacy, &fixture.workspace)?,
        ExplicitInputs,
        "a refused build changes nothing"
    );
    // Forced: explicit to legacy completes and replaces the snapshot.
    let forced = legacy.build_graph_snapshot(
        &fixture.workspace,
        BuildOptions {
            force_rebuild: true,
            ..BuildOptions::legacy_cargo()
        },
    )?;
    assert!(!forced.reused && forced.graph_id != first.graph_id);
    assert_eq!(planning_mode(&legacy, &fixture.workspace)?, LegacyCargo);
    assert_eq!(
        open_current(&legacy.workspace_graph_store(&fixture.workspace)?)?
            .expect("snapshot")
            .graph_id(),
        forced.graph_id
    );
    // And back: the explicit runtime builds over the legacy snapshot.
    let back = fixture.build(&explicit, true)?;
    assert!(!back.reused);
    assert_eq!(
        planning_mode(&explicit, &fixture.workspace)?,
        ExplicitInputs
    );
    assert_eq!(
        back.graph_id, first.graph_id,
        "the same explicit inputs give the same graph"
    );
    Ok(())
}

fn changed(error: &anyhow::Error) -> &rmc_graph_build::InputsChanged {
    error
        .downcast_ref::<rmc_graph_build::InputsChanged>()
        .unwrap_or_else(|| panic!("not the typed InputsChanged: {error:#}"))
}

/// A workspace edit that adds a module file the inputs do not declare, with `lib.rs` naming it.
fn add_undeclared_module(fixture: &Fixture) -> Result<()> {
    std::fs::write(
        fixture.workspace_path.join("src/lib.rs"),
        format!("{LIB}pub mod fresh;\n"),
    )?;
    std::fs::write(
        fixture.workspace_path.join("src/fresh.rs"),
        "pub fn added() {}\n",
    )?;
    Ok(())
}

#[tokio::test]
async fn a_new_source_without_a_declared_probe_is_typed_and_maps_to_sources_changed() -> Result<()>
{
    let fixture = Fixture::new()?;
    let runtime = fixture.directory_runtime()?;
    fixture.build(&runtime, false)?;
    add_undeclared_module(&fixture)?;
    let observer = PlanningProcessObserver::install(true);
    // No declared probe, so the silent recapture sees no structural change and the build finds the file first.
    let error = fixture.build(&runtime, false).unwrap_err();
    assert_eq!(
        changed(&error),
        &rmc_graph_build::InputsChanged::ProbeNotDeclared {
            path: "src/fresh.rs".into()
        },
        "{error:#}"
    );
    let setup = runtime
        .setup_of(&fixture.workspace, &error)
        .expect("the typed error maps to the setup result");
    assert!(
        matches!(&setup.reason, SetupReason::SourcesChanged(detail) if detail.contains("src/fresh.rs")),
        "{setup}"
    );
    assert_eq!(
        (setup.reason.code(), setup.reason.next_step()),
        ("sources_changed", "capture_unit_inputs")
    );
    assert_eq!(setup.expected_path, fixture.inputs_file());
    assert!(
        setup
            .capture_command()
            .starts_with("rmc-input-capture --workspace "),
        "{}",
        setup.capture_command()
    );
    assert_eq!(observer.attempts(), 0);
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn check_and_act_after_a_recapture_are_typed_and_name_build_hypergraph() -> Result<()> {
    let fixture = Fixture::new()?;
    let runtime = fixture.directory_runtime()?;
    fixture.build(&runtime, false)?;
    // A new capture of the same workspace: the file content differs, the snapshot was built from the old one.
    let mut recaptured = inputs(&fixture.workspace_path, LIB, UTIL);
    recaptured.units[0].cfg.insert("recaptured".into());
    std::fs::write(fixture.inputs_file(), serde_json::to_vec(&recaptured)?)?;
    let observer = PlanningProcessObserver::install(true);
    // `simulate` refreshes a stale snapshot itself and is not asked here; check and act refuse.
    for (name, error) in [
        (
            "check_edit",
            runtime
                .check_edit(&fixture.workspace_path, &Fixture::op())
                .await
                .unwrap_err(),
        ),
        (
            "act_edit",
            runtime
                .act_edit(&fixture.workspace_path, &Fixture::op(), None)
                .await
                .unwrap_err(),
        ),
    ] {
        assert!(
            matches!(changed(&error), rmc_graph_build::InputsChanged::InputFileRecaptured { path } if path == &fixture.inputs_file()),
            "{name}: {error:#}"
        );
        let setup = runtime
            .setup_of(&fixture.workspace, &error)
            .expect("the typed error maps to the setup result");
        assert!(
            matches!(setup.reason, SetupReason::InputsRecaptured(_)),
            "{name}: {setup}"
        );
        assert_eq!(
            (setup.reason.code(), setup.reason.next_step()),
            ("inputs_recaptured", "workspace_prepare"),
            "{name}"
        );
        assert!(
            setup
                .to_string()
                .contains("call workspace(action=\"prepare\")"),
            "{setup}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(fixture.workspace_path.join("src/lib.rs"))?,
        LIB,
        "a refused act writes nothing"
    );
    // The named next step works: a build from the recaptured file, then the edit entries are admitted again.
    assert!(!fixture.build(&runtime, false)?.reused);
    runtime
        .check_edit(&fixture.workspace_path, &Fixture::op())
        .await?;
    assert_eq!(observer.attempts(), 0);
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn a_post_apply_refresh_that_needs_a_capture_is_a_typed_result_and_the_edit_stays_applied()
-> Result<()> {
    let create = || rmc_edit_driver::EditVerb::CreateModule {
        parent_module: rmc_edit_driver::VerbTarget::Qualified("fixture".into()),
        module_name: "fresh".into(),
    };
    for declared_probe in [false, true] {
        let fixture = Fixture::new()?;
        if declared_probe {
            // The probe makes the new file a structural change that the policy itself reports during the refresh.
            let probed = inputs_probing(
                &fixture.workspace_path,
                LIB,
                UTIL,
                vec![
                    SourceDiscovery::Absent {
                        path: "src/util/mod.rs".into(),
                    },
                    SourceDiscovery::Absent {
                        path: "src/fresh.rs".into(),
                    },
                ],
            );
            std::fs::write(fixture.inputs_file(), serde_json::to_vec(&probed)?)?;
        }
        let runtime = fixture.directory_runtime()?;
        fixture.build(&runtime, false)?;
        let acted = runtime
            .act_edit(&fixture.workspace_path, &create(), None)
            .await?;
        let ActEdit::Applied {
            applied: true,
            warnings,
            freshness,
            refresh_setup,
            ..
        } = &acted
        else {
            panic!("declared_probe={declared_probe}: {acted:?}")
        };
        assert!(
            fixture.workspace_path.join("src/fresh.rs").exists(),
            "the edit stays applied"
        );
        let setup = refresh_setup.as_ref().unwrap_or_else(|| {
            panic!("declared_probe={declared_probe}: no typed refresh result: {acted:?}")
        });
        assert_eq!(
            (setup.reason.as_str(), setup.next_step.as_str()),
            ("sources_changed", "capture_unit_inputs"),
            "{setup:?}"
        );
        assert!(
            setup
                .capture_command
                .starts_with("rmc-input-capture --workspace "),
            "{setup:?}"
        );
        assert_eq!(
            setup.expected_path,
            fixture.inputs_file().display().to_string()
        );
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains("graph full-refresh")),
            "no warning string for the graph refresh: {warnings:?}"
        );
        assert!(
            freshness.graph.needed && !freshness.graph.succeeded,
            "{freshness:?}"
        );
        let json = serde_json::to_value(&acted)?;
        assert_eq!(json["refresh_setup"]["reason"], "sources_changed", "{json}");
    }
    Ok(())
}
