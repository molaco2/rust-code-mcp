//! Explicit supplied units remain process-free through the public graph and runtime lifecycle.
// rmc-boundary: legacy-cargo
use anyhow::Result;
use rmc_graph_build::native::{CompilationDomain, PlanningProcessObserver};
use rmc_graph_build::unit_inputs::{
    GeneratedInputs, InputCompleteness, ProducerIdentity, SourceDiscovery, SourceOwnership,
    SourceRootInput, UnitInputSet, UnitInputs,
};
use rmc_graph_build::{BuildOptions, UnitPlanSource, build_and_persist};
#[cfg(feature = "rust-edit")]
use rmc_graph_build::{NativeFactScope, live_toolchain_identity_with_options};
use rmc_graph_store::{compute_fingerprint_for_manifest, open_current};
use rmc_workspace_fs::{ArtifactRoot, SourceRel, SourceRoot, WorkspaceRoot};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "rust-edit")]
use std::sync::Mutex;

#[cfg(feature = "rust-edit")]
static CARGO_ENV_LOCK: Mutex<()> = Mutex::new(());

fn inputs(workspace: &rmc_workspace_fs::WorkspaceFs) -> Result<UnitInputSet> {
    let source = SourceRoot::from_workspace(workspace);
    let hash: [u8; 32] = Sha256::digest(
        source
            .read_bounded(
                &SourceRel::new("src/lib.rs")?,
                rmc_workspace_fs::MAX_READ_BYTES,
            )?
            .bytes(),
    )
    .into();
    Ok(UnitInputSet {
        schema: 1,
        producer: ProducerIdentity {
            producer: "native-no-process-test".into(),
            compiler: "supplied-compiler-v1".into(),
            bridge: "supplied-bridge-v1".into(),
        },
        host_triple: "x86_64-unknown-linux-gnu".into(),
        target_triple: "x86_64-unknown-linux-gnu".into(),
        source_roots: vec![SourceRootInput {
            id: "workspace".into(),
            path: workspace.admitted_label().display().to_string(),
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
            sources: BTreeMap::from([("src/lib.rs".into(), hash)]),
            discovery: vec![SourceDiscovery::Absent {
                path: "src/missing.rs".into(),
            }],
            generated: GeneratedInputs {
                completeness: InputCompleteness::Complete,
                ..Default::default()
            },
        }],
        declared_digest: None,
        cfg_profiles: Default::default(),
        external_packages: Default::default(),
    })
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn explicit_lifecycle_build_reuse_force_open_check_apply_refresh_without_processes()
-> Result<()> {
    let target =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/native-no-process");
    std::fs::create_dir_all(&target)?;
    let temp = tempfile::tempdir_in(std::fs::canonicalize(target)?)?;
    let workspace_path = temp.path().join("workspace");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifacts_path)?;
    // Deliberately no Cargo.toml: this mode must not fall back to Cargo discovery.
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let supplied = inputs(&workspace)?;
    let input_bytes = serde_json::to_vec(&supplied)?;
    std::fs::write(workspace_path.join("units.json"), &input_bytes)?;
    let options = BuildOptions {
        plan_source: UnitPlanSource::Explicit(supplied),
        fact_scope: NativeFactScope::WorkspaceAndDependencies,
        input_file_witness: Some(rmc_graph_store::ExplicitInputFile::in_workspace(
            "units.json".into(),
            Sha256::digest(&input_bytes).into(),
        )),
        ..Default::default()
    };
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    let store = runtime.workspace_graph_store(&workspace)?;
    {
        let observer = PlanningProcessObserver::install(true);
        let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
        let first = build_and_persist(&workspace, &store, options.clone())?;
        assert!(!first.reused);
        let reused = build_and_persist(&workspace, &store, options.clone())?;
        assert!(reused.reused);
        assert_eq!(first.graph_id, reused.graph_id);
        let forced = build_and_persist(
            &workspace,
            &store,
            BuildOptions {
                force_rebuild: true,
                ..options.clone()
            },
        )?;
        assert!(!forced.reused);
        assert_eq!(first.graph_id, forced.graph_id);
        let identity = live_toolchain_identity_with_options(&workspace, &options)?;
        let mut session = rmc_edit_driver::EditSession::open_with_toolchain(
            workspace.clone(),
            store.clone(),
            &identity,
        )?;
        session.reopen_with_toolchain(&identity)?;
        assert!(session.snapshot().manifest().explicit_inputs.is_some());
        let manifest = session.snapshot().manifest();
        assert_eq!(
            manifest.planning_mode,
            rmc_graph_store::PlanningMode::ExplicitInputs
        );
        assert_eq!(manifest.source_read_set_digest, manifest.fingerprint);
        let mut weaker = manifest.clone();
        weaker.planning_mode = rmc_graph_store::PlanningMode::LegacyCargo;
        assert!(!rmc_graph_store::runtime_admission_matches(
            &weaker,
            &manifest.fingerprint,
            &identity
        ));
        assert!(!rmc_graph_store::witness_admission_matches(
            &weaker,
            &manifest.fingerprint,
            &manifest.planning_admission_digest
        ));
        assert!(
            rmc_edit_driver::EditSession::open_with_toolchain(
                workspace.clone(),
                store.clone(),
                "legacy-cargo-identity"
            )
            .is_err()
        );
        assert_eq!(observer.attempts(), 0);
        assert_eq!(store_guard.attempts(), 0);
    }
    // Runtime process-test-support installs both thread-local deny guards inside worker calls.
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    runtime.check_edit(&workspace_path, &op).await?;
    runtime.simulate_edit(&workspace_path, &op).await?;
    let outcome = runtime.act_edit(&workspace_path, &op, None).await?;
    assert!(
        matches!(outcome, rmc_runtime::ActEdit::Applied { applied: true, .. }),
        "{outcome:?}"
    );
    assert!(std::fs::read_to_string(workspace_path.join("src/lib.rs"))?.contains("{ 2 }"));
    let current = open_current(&store)?.expect("refreshed snapshot");
    assert_eq!(
        compute_fingerprint_for_manifest(&workspace, current.manifest())?,
        current.fingerprint()
    );
    let refreshed_options = runtime.build_options_for(&workspace)?;
    assert!(
        live_toolchain_identity_with_options(&workspace, &options).is_err(),
        "old exact source hashes must not be silently accepted after an edit"
    );
    assert_eq!(
        live_toolchain_identity_with_options(&workspace, &refreshed_options)?,
        current.manifest().toolchain_identity
    );
    runtime.check_edit(&workspace_path, &op).await?;
    let graph_id = current.graph_id().to_owned();
    let mut changed_input_file = input_bytes;
    changed_input_file.push(b'\n');
    std::fs::write(workspace_path.join("units.json"), changed_input_file)?;
    let drift = runtime.check_edit(&workspace_path, &op).await.unwrap_err();
    assert!(
        format!("{drift:#}").contains("selected unit input file changed"),
        "{drift:#}"
    );
    let refused = runtime
        .build_graph_snapshot(
            &workspace,
            BuildOptions {
                force_rebuild: true,
                ..runtime.build_options_for(&workspace)?
            },
        )
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("selected unit input file changed"),
        "{refused:#}"
    );
    assert_eq!(
        open_current(&store)?.expect("preserved graph").graph_id(),
        graph_id
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn explicit_runtime_options_are_required_after_restart_without_processes() -> Result<()> {
    let _cargo_env_lock = CARGO_ENV_LOCK
        .lock()
        .expect("Cargo environment lock poisoned");
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifacts_path)?;
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let options = BuildOptions {
        plan_source: UnitPlanSource::Explicit(inputs(&workspace)?),
        ..Default::default()
    };

    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    let built = runtime.build_graph_snapshot(&workspace, options.clone())?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let current_id = open_current(&store)?
        .expect("explicit CURRENT")
        .graph_id()
        .to_owned();
    assert_eq!(built.graph_id, current_id);
    drop(runtime);

    let cargo_count = temp.path().join("cargo-count");
    let fake_cargo = temp.path().join("fake-cargo");
    std::fs::write(
        &fake_cargo,
        "#!/bin/sh\nprintf '1\\n' >> \"$RMC_P05_CARGO_COUNT\"\nexit 91\n",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))?;
    }
    let old_cargo = std::env::var_os("CARGO");
    let old_count = std::env::var_os("RMC_P05_CARGO_COUNT");
    // A default runtime must be stopped by the lifecycle guard before the
    // worker can reach the Cargo identity/planning process boundary.
    unsafe {
        std::env::set_var("CARGO", &fake_cargo);
        std::env::set_var("RMC_P05_CARGO_COUNT", &cargo_count);
    }
    // P11 S5a: the restarted runtime is configured for the legacy planner by name (`standalone` is unconfigured now).
    let restarted =
        rmc_runtime::RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifacts_path)?)?;
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    // The text is pinned as a literal (P11 S5b-1): clients see exactly this refusal.
    let expected = "current snapshot uses explicit unit inputs but this runtime is configured for another planning mode; build with force_rebuild to replace the snapshot in the configured mode";
    assert_eq!(rmc_runtime::EXPLICIT_RUNTIME_OPTIONS_REQUIRED, expected);
    let build_error = restarted
        .build_graph_snapshot(&workspace, BuildOptions::legacy_cargo())
        .unwrap_err();
    assert!(
        format!("{build_error:#}").contains(expected),
        "{build_error:#}"
    );
    // P11 S4a: an unconfigured runtime never reaches the explicit-snapshot message or a process: the typed setup error comes first.
    let unconfigured = restarted
        .build_graph_snapshot(&workspace, BuildOptions::default())
        .unwrap_err();
    assert!(
        unconfigured
            .downcast_ref::<rmc_graph_build::BuildSetupRequired>()
            .is_some(),
        "{unconfigured:#}"
    );
    let check_error = restarted
        .check_edit(&workspace_path, &op)
        .await
        .unwrap_err();
    assert!(
        format!("{check_error:#}").contains(expected),
        "{check_error:#}"
    );
    let simulate_error = restarted
        .simulate_edit(&workspace_path, &op)
        .await
        .unwrap_err();
    assert!(
        format!("{simulate_error:#}").contains(expected),
        "{simulate_error:#}"
    );
    let act_error = restarted
        .act_edit(&workspace_path, &op, None)
        .await
        .unwrap_err();
    assert!(format!("{act_error:#}").contains(expected), "{act_error:#}");
    assert_eq!(
        std::fs::read_to_string(workspace_path.join("src/lib.rs"))?,
        "pub fn value() -> u32 { 1 }\n"
    );
    assert_eq!(
        open_current(&store)?.expect("preserved CURRENT").graph_id(),
        current_id
    );

    let resumed = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    assert!(
        resumed.build_graph_snapshot(&workspace, options)?.reused,
        "the admitted explicit options survive a runtime restart"
    );
    resumed.check_edit(&workspace_path, &op).await?;
    resumed.simulate_edit(&workspace_path, &op).await?;
    let applied = resumed.act_edit(&workspace_path, &op, None).await?;
    assert!(
        matches!(applied, rmc_runtime::ActEdit::Applied { applied: true, .. }),
        "{applied:?}"
    );
    let process_count = std::fs::read_to_string(&cargo_count)
        .map(|text| text.lines().count())
        .unwrap_or(0);
    assert_eq!(
        process_count, 0,
        "default runtime refusal must not invoke fake Cargo"
    );
    unsafe {
        match old_cargo {
            Some(value) => std::env::set_var("CARGO", value),
            None => std::env::remove_var("CARGO"),
        };
        match old_count {
            Some(value) => std::env::set_var("RMC_P05_CARGO_COUNT", value),
            None => std::env::remove_var("RMC_P05_CARGO_COUNT"),
        };
    }
    Ok(())
}

/// P11 S4a review: a runtime whose plan source is unconfigured answers every entry with the typed
/// `BuildSetupRequired`, with no process, no source write and no store write.
#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn an_unconfigured_runtime_returns_the_typed_setup_result_from_every_entry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifacts_path)?;
    let source = "pub fn value() -> u32 { 1 }\n";
    std::fs::write(workspace_path.join("src/lib.rs"), source)?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        BuildOptions::default(),
    )?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let typed = |name: &str, error: anyhow::Error| {
        assert!(
            error
                .downcast_ref::<rmc_graph_build::BuildSetupRequired>()
                .is_some(),
            "{name}: {error:#}"
        )
    };
    typed(
        "build_graph_snapshot",
        runtime
            .build_graph_snapshot(&workspace, BuildOptions::default())
            .unwrap_err(),
    );
    typed(
        "check_edit",
        runtime.check_edit(&workspace_path, &op).await.unwrap_err(),
    );
    typed(
        "simulate_edit",
        runtime
            .simulate_edit(&workspace_path, &op)
            .await
            .unwrap_err(),
    );
    typed(
        "act_edit",
        runtime
            .act_edit(&workspace_path, &op, None)
            .await
            .unwrap_err(),
    );
    let target = rmc_edit_driver::VerbTarget::Qualified("fixture::value".into());
    typed(
        "discover_delete_cascade (discovery_session)",
        runtime
            .discover_delete_cascade(&workspace_path, &target, Default::default())
            .await
            .unwrap_err(),
    );
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    assert_eq!(
        std::fs::read_to_string(workspace_path.join("src/lib.rs"))?,
        source,
        "no source write"
    );
    assert!(
        rmc_graph_store::current_graph_id(&store)?.is_none(),
        "no store write"
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn explicit_runtime_options_are_required_before_warm_check_after_options_change() -> Result<()>
{
    let _cargo_env_lock = CARGO_ENV_LOCK
        .lock()
        .expect("Cargo environment lock poisoned");
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifacts_path)?;
    let original_source = "pub fn value() -> u32 { 1 }\n";
    std::fs::write(workspace_path.join("src/lib.rs"), original_source)?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let options = BuildOptions {
        plan_source: UnitPlanSource::Explicit(inputs(&workspace)?),
        ..Default::default()
    };
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    runtime.build_graph_snapshot(&workspace, options)?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let current_id = open_current(&store)?
        .expect("explicit CURRENT")
        .graph_id()
        .to_owned();
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    // Open the explicit session while the workspace still has its admitted options.
    runtime.check_edit(&workspace_path, &op).await?;
    runtime.set_build_options(&workspace, BuildOptions::legacy_cargo());

    let cargo_count = temp.path().join("cargo-count");
    let fake_cargo = temp.path().join("fake-cargo");
    std::fs::write(
        &fake_cargo,
        "#!/bin/sh\nprintf '1\\n' >> \"$RMC_P05_CARGO_COUNT\"\nexit 91\n",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_cargo, std::fs::Permissions::from_mode(0o755))?;
    }
    let old_cargo = std::env::var_os("CARGO");
    let old_count = std::env::var_os("RMC_P05_CARGO_COUNT");
    unsafe {
        std::env::set_var("CARGO", &fake_cargo);
        std::env::set_var("RMC_P05_CARGO_COUNT", &cargo_count);
    }
    let check_error = runtime.check_edit(&workspace_path, &op).await.unwrap_err();
    let process_count = std::fs::read_to_string(&cargo_count)
        .map(|text| text.lines().count())
        .unwrap_or(0);
    unsafe {
        match old_cargo {
            Some(value) => std::env::set_var("CARGO", value),
            None => std::env::remove_var("CARGO"),
        };
        match old_count {
            Some(value) => std::env::set_var("RMC_P05_CARGO_COUNT", value),
            None => std::env::remove_var("RMC_P05_CARGO_COUNT"),
        };
    }
    assert!(format!("{check_error:#}").contains("current snapshot uses explicit unit inputs but this runtime is configured for another planning mode; build with force_rebuild"), "{check_error:#}");
    assert_eq!(
        process_count, 0,
        "warm check refusal must not invoke fake Cargo"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_path.join("src/lib.rs"))?,
        original_source
    );
    assert_eq!(
        open_current(&store)?.expect("preserved CURRENT").graph_id(),
        current_id
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[test]
fn explicit_refresh_requires_admitted_options_before_rebuild() -> Result<()> {
    let target =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/native-no-process");
    std::fs::create_dir_all(&target)?;
    let temp = tempfile::tempdir_in(std::fs::canonicalize(target)?)?;
    let workspace_path = temp.path().join("workspace");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifacts_path)?;
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let options = BuildOptions {
        plan_source: UnitPlanSource::Explicit(inputs(&workspace)?),
        ..Default::default()
    };
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    runtime.build_graph_snapshot(&workspace, options.clone())?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let snapshot = open_current(&store)?.expect("explicit CURRENT");
    let node = snapshot
        .lookup_by_qualified_name("fixture::value")?
        .expect("fixture::value in explicit graph")
        .0;
    let identity = live_toolchain_identity_with_options(&workspace, &options)?;
    let mut session = rmc_edit_driver::EditSession::open_with_toolchain(
        workspace.clone(),
        store.clone(),
        &identity,
    )?;
    session.note_structural(rmc_edit_driver::StructuralChange::NodeInvalidated { node })?;
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Node(node),
        replacement_body: "{ 2 }".into(),
    };
    let original_source = std::fs::read_to_string(workspace_path.join("src/lib.rs"))?;
    let original_graph_id = snapshot.graph_id().to_owned();

    let mut old_wrapper_callbacks = 0;
    let refused = rmc_runtime::apply_edit_with_refresh(
        &mut session,
        runtime.artifact_root(),
        &op,
        &BuildOptions::legacy_cargo(),
        |_root| {
            old_wrapper_callbacks += 1;
            Ok(())
        },
    )
    .unwrap_err();
    assert!(
        format!("{refused:#}").contains(
            "explicit snapshot refresh requires apply_edit_with_refresh with admitted explicit build options"
        ),
        "{refused:#}"
    );
    assert_eq!(
        old_wrapper_callbacks, 0,
        "legacy wrapper must refuse before its rebuild callback"
    );
    assert!(
        session.needs_refresh(),
        "refused refresh leaves the session dirty"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_path.join("src/lib.rs"))?,
        original_source
    );
    assert_eq!(
        open_current(&store)?.expect("preserved CURRENT").graph_id(),
        original_graph_id
    );

    let mut admitted_callbacks = 0;
    let refreshed = rmc_runtime::apply_edit_with_refresh(
        &mut session,
        runtime.artifact_root(),
        &op,
        &options,
        |_root| {
            admitted_callbacks += 1;
            Ok(())
        },
    )?;
    assert!(refreshed.refreshed);
    assert!(refreshed.outcome.applied());
    assert_eq!(
        admitted_callbacks, 1,
        "admitted wrapper performs the refresh callback"
    );
    assert!(
        !session.needs_refresh(),
        "successful refresh reopens a clean session"
    );
    assert!(std::fs::read_to_string(workspace_path.join("src/lib.rs"))?.contains("{ 2 }"));
    Ok(())
}

#[test]
fn explicit_catalog_invalidates_negative_external_and_config_inputs_without_processes() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let external_path = temp.path().join("external");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&external_path)?;
    std::fs::write(workspace_path.join("src/lib.rs"), "pub fn value() {}\n")?;
    std::fs::write(external_path.join("input.txt"), "first")?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let mut supplied = inputs(&workspace)?;
    supplied.source_roots.push(SourceRootInput {
        id: "external".into(),
        path: external_path.display().to_string(),
        ownership: SourceOwnership::Dependency,
    });
    let checked = rmc_graph_build::unit_inputs::validate_unit_inputs(&workspace, &supplied)?;
    let mut catalog = checked.catalog("workspace-and-dependencies")?;
    std::fs::create_dir(workspace_path.join("target"))?;
    let mut artifact = vec![7u8; rmc_workspace_fs::MAX_READ_BYTES + 1];
    std::fs::write(workspace_path.join("target/macro.bin"), &artifact)?;
    let paths = catalog
        .declared_paths
        .get_mut("workspace")
        .expect("workspace path catalog");
    paths.insert("target/macro.bin".into());
    paths.insert("target/missing.bin".into());
    // The dependency root owns no unit, so its read set is declared here: one
    // present input and one negative probe. The witness covers exactly these.
    let external_paths = catalog
        .declared_paths
        .get_mut("external")
        .expect("external path catalog");
    assert!(
        external_paths.is_empty(),
        "a root no unit reads declares nothing until a read is declared"
    );
    external_paths.insert("input.txt".into());
    external_paths.insert("missing.txt".into());
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let before = rmc_graph_store::capture_explicit_planning_input_witness(&workspace, &catalog)?;
    let fingerprint =
        rmc_graph_store::compute_fingerprint_with_catalog(&workspace, Some(&catalog))?;
    std::fs::write(external_path.join("input.txt"), "other")?;
    assert!(rmc_graph_store::validate_planning_input_witness(&workspace, &before).is_err());
    assert_ne!(
        fingerprint,
        rmc_graph_store::compute_fingerprint_with_catalog(&workspace, Some(&catalog))?
    );
    let before_artifact =
        rmc_graph_store::capture_explicit_planning_input_witness(&workspace, &catalog)?;
    artifact[rmc_workspace_fs::MAX_READ_BYTES] = 8;
    std::fs::write(workspace_path.join("target/macro.bin"), &artifact)?;
    assert!(
        rmc_graph_store::validate_planning_input_witness(&workspace, &before_artifact).is_err(),
        "declared large artifacts under target must be witnessed"
    );
    let before_negative =
        rmc_graph_store::capture_explicit_planning_input_witness(&workspace, &catalog)?;
    std::fs::write(workspace_path.join("target/missing.bin"), "appeared")?;
    assert!(
        rmc_graph_store::validate_planning_input_witness(&workspace, &before_negative).is_err(),
        "declared negative paths under target must be witnessed"
    );
    std::fs::remove_file(workspace_path.join("target/missing.bin"))?;
    let before_external_negative =
        rmc_graph_store::capture_explicit_planning_input_witness(&workspace, &catalog)?;
    std::fs::write(external_path.join("missing.txt"), "appeared")?;
    assert!(
        rmc_graph_store::validate_planning_input_witness(&workspace, &before_external_negative)
            .is_err(),
        "a declared absent path under a dependency root must be witnessed as absent"
    );
    std::fs::remove_file(external_path.join("missing.txt"))?;
    std::fs::write(
        workspace_path.join("src/missing.rs"),
        "pub fn appeared() {}",
    )?;
    assert!(rmc_graph_build::unit_inputs::validate_unit_inputs(&workspace, &supplied).is_err());
    std::fs::remove_file(workspace_path.join("src/missing.rs"))?;
    let before_config =
        rmc_graph_store::capture_explicit_planning_input_witness(&workspace, &catalog)?;
    std::fs::create_dir(workspace_path.join(".cargo"))?;
    std::fs::write(
        workspace_path.join(".cargo/config.toml"),
        "[build]\nrustflags = ['--cfg=changed']\n",
    )?;
    assert!(rmc_graph_store::validate_planning_input_witness(&workspace, &before_config).is_err());
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    Ok(())
}

#[test]
fn explicit_catalog_refuses_a_root_that_declares_no_reads() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let external_path = temp.path().join("external");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&external_path)?;
    std::fs::write(workspace_path.join("src/lib.rs"), "pub fn value() {}\n")?;
    std::fs::write(external_path.join("input.txt"), "first")?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let mut supplied = inputs(&workspace)?;
    supplied.source_roots.push(SourceRootInput {
        id: "external".into(),
        path: external_path.display().to_string(),
        ownership: SourceOwnership::Dependency,
    });
    let checked = rmc_graph_build::unit_inputs::validate_unit_inputs(&workspace, &supplied)?;
    let catalog = checked.catalog("workspace-and-dependencies")?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let workspace_paths = &catalog.declared_paths["workspace"];
    for probe in rmc_graph_build::unit_inputs::CheckedUnitInputs::WORKSPACE_ADMISSION_PROBES {
        assert!(
            workspace_paths.contains(std::path::Path::new(probe)),
            "workspace root declares admission probe {probe}"
        );
    }
    assert!(workspace_paths.contains(std::path::Path::new("src/lib.rs")));
    assert!(catalog.declared_paths["external"].is_empty());
    let refused =
        rmc_graph_store::capture_explicit_planning_input_witness(&workspace, &catalog).unwrap_err();
    assert!(
        format!("{refused:#}").contains("explicit source root declares no reads: external"),
        "{refused:#}"
    );
    let refused =
        rmc_graph_store::compute_fingerprint_with_catalog(&workspace, Some(&catalog)).unwrap_err();
    assert!(
        format!("{refused:#}").contains("explicit source root declares no reads: external"),
        "{refused:#}"
    );
    assert!(
        catalog.identity().is_err(),
        "an unwitnessable catalog has no identity"
    );
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn explicit_stale_or_missing_sources_refuse_without_legacy_fallback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&artifacts_path)?;
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 1 }\n",
    )?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let options = BuildOptions {
        plan_source: UnitPlanSource::Explicit(inputs(&workspace)?),
        ..Default::default()
    };
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let first = {
        let observer = PlanningProcessObserver::install(true);
        let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
        let first = build_and_persist(&workspace, &store, options.clone())?;
        assert_eq!(observer.attempts(), 0);
        assert_eq!(store_guard.attempts(), 0);
        first
    };
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    runtime.check_edit(&workspace_path, &op).await?;
    std::fs::write(
        workspace_path.join("src/lib.rs"),
        "pub fn value() -> u32 { 9 }\n",
    )?;
    let error = runtime.check_edit(&workspace_path, &op).await.unwrap_err();
    assert!(format!("{error:#}").contains("source"), "{error:#}");
    assert_eq!(
        open_current(&store)?.expect("unchanged current").graph_id(),
        first.graph_id
    );
    {
        let observer = PlanningProcessObserver::install(true);
        let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
        let stale = build_and_persist(
            &workspace,
            &store,
            BuildOptions {
                force_rebuild: true,
                ..options.clone()
            },
        )
        .unwrap_err();
        assert!(format!("{stale:#}").contains("source"), "{stale:#}");
        std::fs::remove_file(workspace_path.join("src/lib.rs"))?;
        let missing = build_and_persist(&workspace, &store, options).unwrap_err();
        assert!(format!("{missing:#}").contains("source"), "{missing:#}");
        assert_eq!(observer.attempts(), 0);
        assert_eq!(store_guard.attempts(), 0);
    }
    assert_eq!(
        open_current(&store)?.expect("unchanged current").graph_id(),
        first.graph_id
    );
    Ok(())
}

#[cfg(feature = "rust-edit")]
#[tokio::test]
async fn explicit_dependency_drift_refuses_deferred_apply_without_rebuild() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let dependency_path = temp.path().join("dependency");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir(&dependency_path)?;
    std::fs::create_dir(&artifacts_path)?;
    let original = "pub fn value() -> u32 { 1 }\n";
    std::fs::write(workspace_path.join("src/lib.rs"), original)?;
    let dependency_source = "pub fn support() -> u32 { 3 }\n";
    std::fs::write(dependency_path.join("lib.rs"), dependency_source)?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let mut supplied = inputs(&workspace)?;
    let mut dependency = supplied.units[0].clone();
    dependency.id = "dependency-lib".into();
    dependency.package_id = "dependency@1".into();
    dependency.package_name = "dependency".into();
    dependency.crate_name = "dependency".into();
    dependency.target_name = "dependency".into();
    dependency.source_root = "dependency".into();
    dependency.root = "lib.rs".into();
    dependency.discovery.clear();
    dependency.sources = BTreeMap::from([(
        "lib.rs".into(),
        Sha256::digest(dependency_source.as_bytes()).into(),
    )]);
    supplied.units[0]
        .dependency_aliases
        .insert("dep".into(), dependency.id.clone());
    supplied.units.push(dependency);
    supplied.source_roots.push(SourceRootInput {
        id: "dependency".into(),
        path: dependency_path.display().to_string(),
        ownership: SourceOwnership::Dependency,
    });
    let options = BuildOptions {
        plan_source: UnitPlanSource::Explicit(supplied),
        fact_scope: NativeFactScope::WorkspaceAndDependencies,
        ..Default::default()
    };
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let op = rmc_edit_driver::EditVerb::ModifyBody {
        target: rmc_edit_driver::VerbTarget::Qualified("fixture::value".into()),
        replacement_body: "{ 2 }".into(),
    };
    let simulated = runtime.simulate_edit(&workspace_path, &op).await?;
    let graph_id = open_current(&store)?
        .expect("published graph")
        .graph_id()
        .to_owned();
    std::fs::write(
        dependency_path.join("lib.rs"),
        "pub fn support() -> u32 { 4 }\n",
    )?;
    let outcome = runtime
        .act_edit(&workspace_path, &op, Some(simulated.token))
        .await?;
    assert!(
        matches!(&outcome, rmc_runtime::ActEdit::Refused { reason, .. } if reason.contains("explicit input admission failed")),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace_path.join("src/lib.rs"))?,
        original
    );
    assert_eq!(
        open_current(&store)?.expect("preserved graph").graph_id(),
        graph_id
    );
    assert!(runtime.check_edit(&workspace_path, &op).await.is_err());
    std::fs::remove_file(dependency_path.join("lib.rs"))?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let error = live_toolchain_identity_with_options(&workspace, &options).unwrap_err();
    assert!(
        format!("{error:#}").contains("supplied source"),
        "{error:#}"
    );
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    Ok(())
}

#[test]
fn explicit_generated_source_outside_legacy_walk_is_built_and_revalidated() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace_path = temp.path().join("workspace");
    let artifacts_path = temp.path().join("artifacts");
    std::fs::create_dir_all(workspace_path.join("src"))?;
    std::fs::create_dir_all(workspace_path.join("target"))?;
    std::fs::create_dir(&artifacts_path)?;
    let text = "pub fn generated_value() -> u32 { 1 }\n";
    std::fs::write(workspace_path.join("src/lib.rs"), text)?;
    std::fs::write(workspace_path.join("target/generated.rs"), text)?;
    let workspace = WorkspaceRoot::open(&workspace_path)?.handle();
    let mut supplied = inputs(&workspace)?;
    supplied.units[0].root = "target/generated.rs".into();
    supplied.units[0].sources = BTreeMap::from([(
        "target/generated.rs".into(),
        Sha256::digest(text.as_bytes()).into(),
    )]);
    supplied.units[0]
        .generated
        .sources
        .insert("target/generated.rs".into());
    supplied.units[0].discovery.clear();
    std::fs::remove_file(workspace_path.join("src/lib.rs"))?;
    let options = BuildOptions {
        plan_source: UnitPlanSource::Explicit(supplied),
        ..Default::default()
    };
    let runtime = rmc_runtime::RuntimeState::standalone_with_build_options(
        ArtifactRoot::open(&artifacts_path)?,
        options.clone(),
    )?;
    let store = runtime.workspace_graph_store(&workspace)?;
    let observer = PlanningProcessObserver::install(true);
    let store_guard = rmc_graph_store::fingerprint::deny_processes_for_test();
    let built = build_and_persist(&workspace, &store, options.clone())?;
    let snapshot = open_current(&store)?.expect("generated source snapshot");
    assert!(snapshot.read_txn()?.nodes()?.any(|entry| {
        entry.is_ok_and(|(_, node)| node.file.as_deref() == Some("target/generated.rs"))
    }));
    assert_eq!(
        compute_fingerprint_for_manifest(&workspace, snapshot.manifest())?,
        built.fingerprint
    );
    std::fs::write(
        workspace_path.join("target/generated.rs"),
        "pub fn generated_value() -> u32 { 2 }\n",
    )?;
    assert_ne!(
        compute_fingerprint_for_manifest(&workspace, snapshot.manifest())?,
        built.fingerprint
    );
    assert!(
        build_and_persist(
            &workspace,
            &store,
            BuildOptions {
                force_rebuild: true,
                ..options
            }
        )
        .is_err()
    );
    assert_eq!(
        open_current(&store)?.expect("preserved current").graph_id(),
        built.graph_id
    );
    assert_eq!(observer.attempts(), 0);
    assert_eq!(store_guard.attempts(), 0);
    Ok(())
}
