use super::*;
use rmc_graph_build::UnitPlanSource;
use rmc_graph_build::unit_walk::{publish_unit_input_pair, refresh_workspace_sources};
use rmc_workspace_fs::WorkspaceRoot;

fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| OsString::from(value))
    }
}

fn parse(
    flag_path: Option<&str>,
    flag_legacy: bool,
    pairs: &[(&str, &str)],
) -> Result<BuildInputPolicy, String> {
    BuildInputPolicy::from_sources(flag_path.map(PathBuf::from), flag_legacy, env(pairs))
}

#[test]
fn no_flag_and_no_environment_is_explicit_inputs_in_the_default_directory() {
    assert!(matches!(
        parse(None, false, &[]),
        Ok(BuildInputPolicy::UnitInputs(None))
    ));
    assert!(matches!(
        parse(
            None,
            false,
            &[(UNIT_INPUTS_ENV, ""), (LEGACY_CARGO_ENV, "")]
        ),
        Ok(BuildInputPolicy::UnitInputs(None))
    ));
    assert!(matches!(
        parse(None, false, &[(LEGACY_CARGO_ENV, "0")]),
        Ok(BuildInputPolicy::UnitInputs(None))
    ));
}

#[test]
fn flags_and_environment_each_select_their_mode() {
    assert!(
        matches!(parse(Some("/inputs.json"), false, &[]), Ok(BuildInputPolicy::UnitInputs(Some(path))) if path == Path::new("/inputs.json"))
    );
    assert!(
        matches!(parse(None, false, &[(UNIT_INPUTS_ENV, "/from/env")]), Ok(BuildInputPolicy::UnitInputs(Some(path))) if path == Path::new("/from/env"))
    );
    assert!(
        matches!(parse(Some("/flag"), false, &[(UNIT_INPUTS_ENV, "/env")]), Ok(BuildInputPolicy::UnitInputs(Some(path))) if path == Path::new("/flag")),
        "the flag wins over the environment"
    );
    assert!(matches!(
        parse(None, true, &[]),
        Ok(BuildInputPolicy::LegacyCargo)
    ));
    assert!(matches!(
        parse(None, false, &[(LEGACY_CARGO_ENV, "1")]),
        Ok(BuildInputPolicy::LegacyCargo)
    ));
}

#[test]
fn two_choices_from_the_same_kind_of_source_are_a_usage_error() {
    for (path, legacy, pairs) in [
        (Some("/u"), true, &[][..]),
        (
            None,
            false,
            &[(LEGACY_CARGO_ENV, "1"), (UNIT_INPUTS_ENV, "/u")][..],
        ),
    ] {
        let error = parse(path, legacy, pairs).unwrap_err();
        assert!(error.contains("mutually exclusive"), "{error}");
    }
}

#[test]
fn a_flag_wins_over_the_environment_variable_of_either_mode() {
    assert!(
        matches!(
            parse(None, true, &[(UNIT_INPUTS_ENV, "/u")]),
            Ok(BuildInputPolicy::LegacyCargo)
        ),
        "--legacy-cargo over RMC_UNIT_INPUTS"
    );
    assert!(
        matches!(parse(Some("/u"), false, &[(LEGACY_CARGO_ENV, "1")]), Ok(BuildInputPolicy::UnitInputs(Some(path))) if path == Path::new("/u")),
        "--unit-inputs over RMC_LEGACY_CARGO=1"
    );
    assert!(
        matches!(parse(Some("/flag"), false, &[(LEGACY_CARGO_ENV, "1"), (UNIT_INPUTS_ENV, "/env")]), Ok(BuildInputPolicy::UnitInputs(Some(path))) if path == Path::new("/flag"))
    );
    assert!(matches!(
        parse(
            None,
            true,
            &[(LEGACY_CARGO_ENV, "1"), (UNIT_INPUTS_ENV, "/env")]
        ),
        Ok(BuildInputPolicy::LegacyCargo)
    ));
}

#[test]
fn an_unsupported_legacy_environment_value_is_refused() {
    let error = parse(None, false, &[(LEGACY_CARGO_ENV, "yes")]).unwrap_err();
    assert!(
        error.contains(LEGACY_CARGO_ENV) && error.contains("yes"),
        "{error}"
    );
}

#[test]
fn a_flag_ignores_an_unsupported_legacy_environment_value() {
    assert!(
        matches!(parse(Some("/u"), false, &[(LEGACY_CARGO_ENV, "yes")]), Ok(BuildInputPolicy::UnitInputs(Some(path))) if path == Path::new("/u"))
    );
    assert!(matches!(
        parse(None, true, &[(LEGACY_CARGO_ENV, "yes")]),
        Ok(BuildInputPolicy::LegacyCargo)
    ));
}

#[test]
fn a_relative_input_path_becomes_absolute_and_normalized() {
    let Ok(BuildInputPolicy::UnitInputs(Some(path))) =
        parse(Some("inputs/./nested/../units.json"), false, &[])
    else {
        panic!("a path policy")
    };
    assert!(
        path.is_absolute() && path.ends_with("inputs/units.json"),
        "{}",
        path.display()
    );
    assert!(
        !path
            .components()
            .any(|part| matches!(part, Component::CurDir | Component::ParentDir))
    );
}

fn workspace(temp: &tempfile::TempDir) -> WorkspaceFs {
    let path = temp.path().join("workspace");
    std::fs::create_dir_all(&path).unwrap();
    WorkspaceRoot::open(&path).unwrap().handle()
}

#[test]
fn the_expected_path_is_the_file_or_the_workspace_key_file_of_a_directory() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = workspace(&temp);
    let hash = workspace_file_name(&workspace);
    let artifacts = temp.path().join("artifacts");
    let expected = |location: Option<PathBuf>| {
        BuildInputPolicy::UnitInputs(location).expected_path(&workspace, &artifacts)
    };
    let file = temp.path().join("one.json");
    std::fs::write(&file, b"{}").unwrap();
    assert_eq!(
        expected(Some(file.clone())),
        Some(file),
        "an existing file is that file"
    );
    let dir = temp.path().join("dir");
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(
        expected(Some(dir.clone())),
        Some(dir.join(&hash)),
        "a directory holds <workspace_layout_key>.json"
    );
    assert_eq!(
        expected(Some(temp.path().join("missing.json"))),
        Some(temp.path().join("missing.json")),
        "a missing .json path is a file"
    );
    assert_eq!(
        expected(Some(temp.path().join("Missing.JSON"))),
        Some(temp.path().join("Missing.JSON")),
        "the suffix is matched without case"
    );
    assert_eq!(
        expected(Some(temp.path().join("units.txt"))),
        Some(temp.path().join("units.txt").join(&hash)),
        "another suffix names a directory"
    );
    assert_eq!(
        expected(Some(temp.path().join("missing-dir"))),
        Some(temp.path().join("missing-dir").join(&hash)),
        "a missing path without .json is a directory"
    );
    assert_eq!(
        expected(None),
        Some(artifacts.join("unit-inputs").join(&hash)),
        "the default directory is under the artifact root"
    );
    assert_eq!(
        BuildInputPolicy::LegacyCargo.expected_path(&workspace, &artifacts),
        None
    );
    let other = WorkspaceRoot::open(temp.path()).unwrap().handle();
    assert_ne!(
        expected(Some(dir.clone())),
        BuildInputPolicy::UnitInputs(Some(dir)).expected_path(&other, &artifacts),
        "each workspace has its own file"
    );
}

#[test]
fn the_workspace_file_key_is_the_graph_store_layout_key_and_ignores_the_label() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = workspace(&temp);
    let alias = WorkspaceRoot::open(&temp.path().join("workspace").join("..").join("workspace"))
        .unwrap()
        .handle();
    assert_ne!(
        alias.admitted_label(),
        workspace.admitted_label(),
        "two lexical labels of one root"
    );
    assert_eq!(workspace_file_name(&alias), workspace_file_name(&workspace));
    assert_eq!(
        workspace_file_name(&workspace),
        format!(
            "{}.json",
            rmc_graph_store::workspace_layout_key(workspace.identity())
        )
    );
    assert_ne!(
        workspace_file_name(&workspace),
        format!(
            "{}.json",
            rmc_graph_model::workspace_hash(workspace.admitted_label())
        )
    );
}

#[test]
fn a_symbolic_link_as_the_input_file_or_its_directory_gets_a_named_message() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = workspace(&temp);
    let real = temp.path().join("real.json");
    std::fs::write(&real, b"{}").unwrap();
    let link = temp.path().join("link.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let real_dir = temp.path().join("real-dir");
    std::fs::create_dir(&real_dir).unwrap();
    let link_dir = temp.path().join("link-dir");
    std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
    for location in [link, link_dir] {
        let setup = BuildInputPolicy::UnitInputs(Some(location.clone()))
            .resolve(&workspace, temp.path())
            .unwrap_err();
        let SetupReason::InvalidInputs(detail) = &setup.reason else {
            panic!("{setup}")
        };
        assert!(
            detail.contains("symbolic link") && detail.contains(&*location.to_string_lossy()),
            "{detail}"
        );
    }
}

#[test]
fn legacy_and_fixed_policies_resolve_without_reading_any_file() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = workspace(&temp);
    let legacy = BuildInputPolicy::LegacyCargo
        .resolve(&workspace, temp.path())
        .unwrap();
    assert!(
        matches!(legacy.plan_source, UnitPlanSource::LegacyCargo)
            && legacy.input_file_witness.is_none()
    );
    let fixed = BuildInputPolicy::fixed(BuildOptions {
        workers: 3,
        ..BuildOptions::default()
    })
    .resolve(&workspace, temp.path())
    .unwrap();
    assert!(matches!(fixed.plan_source, UnitPlanSource::Unconfigured) && fixed.workers == 3);
}

#[test]
fn a_missing_file_is_the_setup_result_with_the_capture_command() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = workspace(&temp);
    let policy = BuildInputPolicy::UnitInputs(Some(temp.path().join("inputs")));
    let setup = policy.resolve(&workspace, temp.path()).unwrap_err();
    assert_eq!(setup.reason, SetupReason::MissingInputs);
    assert_eq!(
        setup,
        policy.setup_required(&workspace, temp.path(), SetupReason::MissingInputs)
    );
    let command = setup.capture_command();
    assert!(
        command.starts_with(&format!(
            "rmc-input-capture --workspace {} --output ",
            workspace.admitted_label().display()
        )),
        "{command}"
    );
    assert!(
        command.ends_with(&workspace_file_name(&workspace)),
        "{command}"
    );
    assert!(setup.to_string().contains(&command));
}

#[test]
fn the_capture_command_quotes_paths_with_spaces() {
    let setup = SetupRequired {
        workspace: PathBuf::from("/a b/ws"),
        expected_path: PathBuf::from("/it's/x.json"),
        reason: SetupReason::MissingInputs,
    };
    assert_eq!(
        setup.capture_command(),
        "rmc-input-capture --workspace '/a b/ws' --output '/it'\\''s/x.json'"
    );
}

fn make_sidecar_fixture(
    name: &str,
) -> (
    tempfile::TempDir,
    PathBuf,
    WorkspaceFs,
    ArtifactFs,
    PathBuf,
    PathBuf,
) {
    use rmc_graph_build::unit_walk::{HostConfigScope, collect_plan_sidecar};
    use std::collections::BTreeMap;

    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/build-inputs-tests");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::Builder::new()
        .prefix(&format!("{name}-"))
        .tempdir_in(&base)
        .unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws_path = root.join("ws");
    let art_path = root.join("artifacts");
    std::fs::create_dir_all(ws_path.join("src")).unwrap();
    std::fs::create_dir_all(&art_path).unwrap();
    std::fs::write(
        ws_path.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib_src = "pub mod util;\npub fn value() -> u32 { util::helper() }\n";
    let util_src = "pub fn helper() -> u32 { 1 }\n";
    std::fs::write(ws_path.join("src/lib.rs"), lib_src).unwrap();
    std::fs::write(ws_path.join("src/util.rs"), util_src).unwrap();

    let workspace = WorkspaceRoot::open(&ws_path).unwrap().handle();
    let artifacts = ArtifactRoot::open(&art_path).unwrap().handle();
    let lib_hash: [u8; 32] = Sha256::digest(lib_src.as_bytes()).into();
    let util_hash: [u8; 32] = Sha256::digest(util_src.as_bytes()).into();

    let raw = serde_json::json!({
        "schema": 1,
        "producer": {
            "producer": "phase4-unit-test-v1",
            "compiler": "supplied-compiler-v1",
            "bridge": "supplied-bridge-v1"
        },
        "host_triple": "x86_64-unknown-linux-gnu",
        "target_triple": "x86_64-unknown-linux-gnu",
        "source_roots": [{"id": "workspace", "path": ws_path, "ownership": "workspace"}],
        "units": [{
            "id": "demo-lib",
            "package_id": "demo@0.1.0",
            "package_name": "demo",
            "crate_name": "demo",
            "target_name": "demo",
            "target_kind": "lib",
            "source_root": "workspace",
            "root": "src/lib.rs",
            "edition": "2021",
            "target_triple": "x86_64-unknown-linux-gnu",
            "domain": "target",
            "cfg": [],
            "cfg_completeness": "complete",
            "features": [],
            "check_cfg": [],
            "semantic_options": {},
            "dependency_aliases": {},
            "sources": {"src/lib.rs": lib_hash, "src/util.rs": util_hash},
            "discovery": [],
            "generated": {
                "completeness": "complete",
                "environment": {},
                "sources": [],
                "host_outputs": {}
            }
        }],
        "declared_digest": null
    });
    let mut set: UnitInputSet = serde_json::from_value(raw).unwrap();
    set.declared_digest = Some(set.digest().unwrap());
    let initial_sidecar = collect_plan_sidecar(
        &workspace,
        &set,
        BTreeMap::from([("demo-lib".to_string(), true)]),
        BTreeMap::from([("demo-lib".to_string(), Default::default())]),
        &HostConfigScope::default(),
    )
    .unwrap();
    // Populate realistic walker `sources` and `discovery` probes matching `rmc-input-capture`.
    let RefreshOutcome::Refreshed {
        unit_inputs: set,
        sidecar,
    } = refresh_workspace_sources(&set, Some(&initial_sidecar), &workspace).unwrap()
    else {
        panic!("initial fixture refresh must succeed");
    };
    let units_dir = art_path.join(DEFAULT_UNIT_INPUTS_DIR);
    std::fs::create_dir_all(&units_dir).unwrap();
    let units_path = units_dir.join(workspace_file_name(&workspace));
    let sidecar_path = rmc_graph_build::unit_walk::sidecar_path_for(&units_path);
    publish_unit_input_pair(
        &units_path,
        &serde_json::to_vec(&set).unwrap(),
        &sidecar.to_json_bytes().unwrap(),
        false,
    )
    .unwrap();

    (dir, ws_path, workspace, artifacts, units_path, sidecar_path)
}

fn read_sidecar(path: &Path) -> rmc_graph_build::unit_walk::PlanSidecar {
    rmc_graph_build::unit_walk::PlanSidecar::from_json_bytes(&std::fs::read(path).unwrap()).unwrap()
}

fn write_sidecar(path: &Path, sidecar: &rmc_graph_build::unit_walk::PlanSidecar) {
    std::fs::write(path, sidecar.to_json_bytes().unwrap()).unwrap();
}

fn assert_pair_digest_matches(units_path: &Path, sidecar_path: &Path) -> UnitInputSet {
    let set = UnitInputSet::from_json(&std::fs::read(units_path).unwrap()).unwrap();
    assert_eq!(
        set.declared_digest,
        Some(read_sidecar(sidecar_path).unit_inputs_digest)
    );
    set
}

fn assert_static_plan_refused(setup: &SetupRequired) {
    assert_eq!(setup.reason.code(), "sources_changed", "{setup}");
    assert!(
        setup
            .reason
            .plan_trigger()
            .is_some_and(|trigger| trigger.starts_with("static plan refused:")),
        "{setup}"
    );
}

#[test]
fn backup_path_and_plan_trigger_classification() {
    let path = Path::new("/art/unit-inputs/abc123.json");
    assert_eq!(
        backup_path_for(path),
        PathBuf::from("/art/unit-inputs/abc123.json.prev")
    );
    assert_eq!(
        SetupReason::SourcesChanged("plan input changed: Cargo.toml".into()).plan_trigger(),
        Some("plan input changed: Cargo.toml")
    );
    assert_eq!(
        SetupReason::SourcesChanged("plan directory changed: crates/gamma".into()).plan_trigger(),
        Some("plan directory changed: crates/gamma")
    );
    assert_eq!(
        SetupReason::SourcesChanged(
            "the listed source src/a.rs is gone (no plan side file)".into()
        )
        .plan_trigger(),
        Some("no plan side file")
    );
    assert_eq!(
        SetupReason::SourcesChanged(
            "the path src/extra.rs is not declared by the unit inputs".into()
        )
        .plan_trigger(),
        None
    );
    assert_eq!(SetupReason::MissingInputs.plan_trigger(), None);
}

#[test]
fn entry_point_a_refreshes_atomically_with_prev_backup_and_chains_edits() {
    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("entry-a");
    let original_bytes = std::fs::read(&units_path).unwrap();
    let policy = BuildInputPolicy::UnitInputs(None);

    // Edit 1 (Entry point A): rename `src/util.rs` -> `src/extra.rs` (triggers SourceGone).
    std::fs::remove_file(ws_path.join("src/util.rs")).unwrap();
    std::fs::write(
        ws_path.join("src/lib.rs"),
        "pub mod extra;\npub fn value() -> u32 { extra::helper() }\n",
    )
    .unwrap();
    std::fs::write(
        ws_path.join("src/extra.rs"),
        "pub fn helper() -> u32 { 2 }\n",
    )
    .unwrap();

    let lease = WorkspaceEditLease::acquire(&artifacts, &workspace).unwrap();
    let opts = policy
        .resolve_with_lease(
            &workspace,
            artifacts.admitted_label(),
            RefreshLease::Held {
                artifact_root: &artifacts,
                lease: &lease,
            },
        )
        .expect("Entry point A refreshes under held writer lease");
    let UnitPlanSource::Explicit(refreshed) = &opts.plan_source else {
        panic!("expected explicit unit inputs");
    };
    assert!(refreshed.units[0].sources.contains_key("src/extra.rs"));
    assert!(!refreshed.units[0].sources.contains_key("src/util.rs"));

    // `.prev` preserves the exact prior bytes, `.json` is updated, and `.plan.json` digest matches.
    let prev_path = backup_path_for(&units_path);
    assert_eq!(std::fs::read(&prev_path).unwrap(), original_bytes);
    let after_edit1_bytes = std::fs::read(&units_path).unwrap();
    let _ = assert_pair_digest_matches(&units_path, &sidecar_path);
    assert_eq!(
        opts.input_file_witness.as_ref().unwrap().content_hash,
        <[u8; 32]>::from(Sha256::digest(&after_edit1_bytes))
    );

    // Edit 2 (Chained Entry point A): remove `src/extra.rs` immediately without manual capture.
    std::fs::remove_file(ws_path.join("src/extra.rs")).unwrap();
    std::fs::write(ws_path.join("src/lib.rs"), "pub fn value() -> u32 { 3 }\n").unwrap();
    let opts2 = policy
        .resolve_with_lease(
            &workspace,
            artifacts.admitted_label(),
            RefreshLease::Held {
                artifact_root: &artifacts,
                lease: &lease,
            },
        )
        .expect("second chained Entry point A refresh succeeds");
    let UnitPlanSource::Explicit(refreshed2) = &opts2.plan_source else {
        panic!("expected explicit unit inputs");
    };
    assert!(!refreshed2.units[0].sources.contains_key("src/extra.rs"));
    assert_eq!(std::fs::read(&prev_path).unwrap(), after_edit1_bytes);
    let _ = assert_pair_digest_matches(&units_path, &sidecar_path);
}

#[test]
fn plan_input_change_returns_needs_plan_without_overwriting_inputs() {
    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("plan-change");
    let before_units = std::fs::read(&units_path).unwrap();
    let before_sidecar = std::fs::read(&sidecar_path).unwrap();
    let policy = BuildInputPolicy::UnitInputs(None);

    // Edit Cargo.toml (a plan input) without deleting any `.rs` file.
    std::fs::write(
        ws_path.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let setup = policy
        .resolve(&workspace, artifacts.admitted_label())
        .unwrap_err();
    assert_static_plan_refused(&setup);
    assert_eq!(std::fs::read(&units_path).unwrap(), before_units);
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), before_sidecar);
    assert!(!backup_path_for(&units_path).exists());
}

#[test]
fn legacy_capture_without_sidecar_returns_sources_changed_without_overwriting() {
    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("no-sidecar");
    std::fs::remove_file(&sidecar_path).unwrap();
    let before_units = std::fs::read(&units_path).unwrap();
    std::fs::remove_file(ws_path.join("src/util.rs")).unwrap();
    std::fs::write(ws_path.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();

    let setup = BuildInputPolicy::UnitInputs(None)
        .resolve(&workspace, artifacts.admitted_label())
        .unwrap_err();
    assert_static_plan_refused(&setup);
    assert_eq!(std::fs::read(&units_path).unwrap(), before_units);
    assert!(!backup_path_for(&units_path).exists());
}

#[test]
fn atomic_refresh_fails_cleanly_on_symlink_backup_without_corrupting() {
    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("symlink-prev");
    let before_units = std::fs::read(&units_path).unwrap();
    let before_sidecar = std::fs::read(&sidecar_path).unwrap();
    let decoy = units_path.parent().unwrap().join("decoy.txt");
    std::fs::write(&decoy, b"untouched").unwrap();
    std::os::unix::fs::symlink(&decoy, backup_path_for(&units_path)).unwrap();

    std::fs::remove_file(ws_path.join("src/util.rs")).unwrap();
    std::fs::write(ws_path.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();

    let setup = BuildInputPolicy::UnitInputs(None)
        .resolve(&workspace, artifacts.admitted_label())
        .unwrap_err();
    assert_eq!(setup.reason.code(), "invalid_inputs", "{setup}");
    assert_eq!(std::fs::read(&units_path).unwrap(), before_units);
    assert_eq!(std::fs::read(&sidecar_path).unwrap(), before_sidecar);
    assert_eq!(std::fs::read(&decoy).unwrap(), b"untouched");
}

#[test]
fn content_edit_removing_mod_kept_and_adding_option_env_rewalks_while_body_edit_skips_disk_write() {
    use rmc_graph_build::unit_inputs::InputCompleteness;

    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("content-rewalk");
    let policy = BuildInputPolicy::UnitInputs(None);

    // 1. Ordinary body-only edit: must NOT rewrite `<hash>.json` or create `.prev`.
    let before_body_bytes = std::fs::read(&units_path).unwrap();
    std::fs::write(
        ws_path.join("src/util.rs"),
        "pub fn helper() -> u32 { 99 }\n",
    )
    .unwrap();
    let body_opts = policy
        .resolve(&workspace, artifacts.admitted_label())
        .expect("body-only edit resolves cleanly");
    assert_eq!(
        std::fs::read(&units_path).unwrap(),
        before_body_bytes,
        "body-only edit must not churn capture file on disk"
    );
    assert!(!backup_path_for(&units_path).exists());
    let UnitPlanSource::Explicit(body_inputs) = &body_opts.plan_source else {
        panic!("expected explicit inputs");
    };
    assert!(body_inputs.units[0].sources.contains_key("src/util.rs"));
    assert_eq!(
        body_inputs.units[0].generated.completeness,
        InputCompleteness::Complete
    );

    // 2. Content edit removing `mod util;` (leaving `src/util.rs` on disk) + adding uncaptured
    // `option_env!`: must re-walk, drop `src/util.rs`, record `Partial`, and atomically update.
    std::fs::write(
        ws_path.join("src/lib.rs"),
        "pub fn value() -> Option<&'static str> { option_env!(\"UNCAPTURED_REVIEW_VAR\") }\n",
    )
    .unwrap();
    assert!(
        ws_path.join("src/util.rs").is_file(),
        "util.rs stays on disk"
    );

    // Read-only lease refuses rather than admitting stale `src/util.rs` / wrong `Complete`.
    let ro_err = policy
        .resolve_with_lease(
            &workspace,
            artifacts.admitted_label(),
            RefreshLease::ReadOnly,
        )
        .unwrap_err();
    assert_eq!(ro_err.reason.code(), "sources_changed", "{ro_err}");
    assert_eq!(std::fs::read(&units_path).unwrap(), before_body_bytes);

    // Writable lease re-walks and persists atomically.
    let opts = policy
        .resolve(&workspace, artifacts.admitted_label())
        .expect("content edit changing discovery/completeness refreshes atomically");
    let UnitPlanSource::Explicit(refreshed) = &opts.plan_source else {
        panic!("expected explicit inputs");
    };
    assert!(
        !refreshed.units[0].sources.contains_key("src/util.rs"),
        "orphaned src/util.rs must be dropped from sources"
    );
    assert_eq!(
        refreshed.units[0].generated.completeness,
        InputCompleteness::Partial,
        "uncaptured option_env! must flip completeness to Partial"
    );
    assert_eq!(
        std::fs::read(backup_path_for(&units_path)).unwrap(),
        before_body_bytes
    );
    let disk_set = assert_pair_digest_matches(&units_path, &sidecar_path);
    assert!(!disk_set.units[0].sources.contains_key("src/util.rs"));
    assert_eq!(
        disk_set.units[0].generated.completeness,
        InputCompleteness::Partial
    );
}

#[test]
fn mixed_pair_fails_closed_and_interrupted_commit_recovers_from_pending_sidecar() {
    use rmc_graph_build::unit_walk::{HostConfigScope, collect_plan_sidecar};
    use std::collections::BTreeMap;

    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("mixed-pair");
    let policy = BuildInputPolicy::UnitInputs(None);

    // 1. Corrupt/mismatch sidecar digest with NO `.plan.json.next` -> must FAIL CLOSED even for
    // ReadOnly and even if Cargo.toml changed.
    let mut mismatched = read_sidecar(&sidecar_path);
    mismatched.unit_inputs_digest = [0xAA; 32];
    write_sidecar(&sidecar_path, &mismatched);

    for lease in [RefreshLease::ReadOnly, RefreshLease::Acquire(&artifacts)] {
        let err = policy
            .resolve_with_lease(&workspace, artifacts.admitted_label(), lease)
            .unwrap_err();
        assert_eq!(err.reason.code(), "sources_changed", "{err}");
        assert!(
            err.reason
                .detail()
                .is_some_and(|d| d.contains("digest does not match")),
            "{err}"
        );
    }

    // 2. Simulate interrupted commit: old mismatched `.plan.json` + matching `.plan.json.next`!
    let disk_set = UnitInputSet::from_json(&std::fs::read(&units_path).unwrap()).unwrap();
    let valid_sidecar = collect_plan_sidecar(
        &workspace,
        &disk_set,
        BTreeMap::from([("demo-lib".to_string(), true)]),
        BTreeMap::from([("demo-lib".to_string(), Default::default())]),
        &HostConfigScope::default(),
    )
    .unwrap();
    std::fs::write(
        pending_sidecar_path_for(&units_path),
        valid_sidecar.to_json_bytes().unwrap(),
    )
    .unwrap();

    // Recovery succeeds cleanly when Cargo.toml is unchanged.
    policy
        .resolve(&workspace, artifacts.admitted_label())
        .expect("matching .plan.json.next recovers interrupted commit");

    // And a subsequent Cargo.toml edit is caught via the recovered sidecar!
    std::fs::write(
        ws_path.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let err = policy
        .resolve(&workspace, artifacts.admitted_label())
        .unwrap_err();
    assert_static_plan_refused(&err);
}

#[test]
fn external_unit_inputs_outside_artifact_root_is_strictly_read_only() {
    let (_dir, ws_path, workspace, artifacts, managed_units_path, managed_sidecar_path) =
        make_sidecar_fixture("external-ro");
    // Copy the valid pair to an external path OUTSIDE `<artifact_root>/unit-inputs/`.
    let external_dir = artifacts
        .admitted_label()
        .parent()
        .unwrap()
        .join("external");
    std::fs::create_dir_all(&external_dir).unwrap();
    let external_units = external_dir.join("shared-units.json");
    let external_sidecar = rmc_graph_build::unit_walk::sidecar_path_for(&external_units);
    let original_units = std::fs::read(&managed_units_path).unwrap();
    let original_sidecar = std::fs::read(&managed_sidecar_path).unwrap();
    std::fs::write(&external_units, &original_units).unwrap();
    std::fs::write(&external_sidecar, &original_sidecar).unwrap();

    assert!(
        !is_server_managed_capture(&external_units, artifacts.admitted_label()),
        "external file must not be classified as server-managed"
    );
    assert!(
        is_server_managed_capture(&managed_units_path, artifacts.admitted_label()),
        "default file under artifact_root/unit-inputs must be server-managed"
    );

    let policy = BuildInputPolicy::UnitInputs(Some(external_units.clone()));

    // Discovery-changing content edit and structural edit must both leave `external_units` untouched.
    let assert_external_read_only = || {
        let err = policy
            .resolve(&workspace, artifacts.admitted_label())
            .unwrap_err();
        assert_eq!(err.reason.code(), "sources_changed", "{err}");
        assert!(
            err.reason
                .detail()
                .is_some_and(|d| d.contains("external/read-only")),
            "{err}"
        );
        assert_eq!(std::fs::read(&external_units).unwrap(), original_units);
        assert_eq!(std::fs::read(&external_sidecar).unwrap(), original_sidecar);
        assert!(!backup_path_for(&external_units).exists());
    };
    std::fs::write(ws_path.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();
    assert_external_read_only();
    std::fs::remove_file(ws_path.join("src/util.rs")).unwrap();
    assert_external_read_only();
}

#[test]
fn tampered_host_path_in_sidecar_fails_closed_without_opening_path() {
    use rmc_graph_build::unit_walk::FileHashState;

    let (_dir, _ws_path, workspace, artifacts, _units_path, sidecar_path) =
        make_sidecar_fixture("tampered-host");
    let mut sidecar = read_sidecar(&sidecar_path);
    let outside = artifacts
        .admitted_label()
        .parent()
        .unwrap()
        .join("secret-outside-scope.toml");
    std::fs::write(&outside, b"secret = true\n").unwrap();
    sidecar.host_config_files.insert(
        outside.display().to_string(),
        FileHashState::Present { sha256: [0u8; 32] },
    );
    write_sidecar(&sidecar_path, &sidecar);

    let policy = BuildInputPolicy::UnitInputs(None);
    for lease in [RefreshLease::ReadOnly, RefreshLease::Acquire(&artifacts)] {
        let err = policy
            .resolve_with_lease(&workspace, artifacts.admitted_label(), lease)
            .unwrap_err();
        assert_eq!(err.reason.code(), "sources_changed", "{err}");
        assert_eq!(
            err.reason.plan_trigger(),
            Some("plan sidecar contains host path outside allowed Cargo config scope"),
            "{err}"
        );
    }
}

fn test_explicit_manifest(
    ws_path: &Path,
    units_path: &Path,
) -> (UnitInputSet, rmc_graph_store::GraphManifest) {
    let units_bytes = std::fs::read(units_path).unwrap();
    let raw_file_digest: [u8; 32] = Sha256::digest(&units_bytes).into();
    let disk_set = UnitInputSet::from_json(&units_bytes).unwrap();
    let canonical_digest = disk_set.digest().unwrap();
    let manifest = serde_json::from_value(serde_json::json!({
        "graph_id": "test-manifest",
        "workspace_root": ws_path,
        "workspace_hash": "test-hash",
        "fingerprint": "test-fp",
        "schema_version": 1,
        "planning_mode": "explicit_inputs",
        "unit_input_digest": hex_digest_32(&canonical_digest),
        "explicit_inputs": {
            "version": 1,
            "plan_digest": hex_digest_32(&canonical_digest),
            "unit_inputs": {},
            "fact_scope": "explicit",
            "source_roots": [],
            "declared_paths": {},
            "selected_input_file": ExplicitInputFile::at_absolute_path(units_path.to_path_buf(), raw_file_digest),
        },
        "created_at_unix": 0,
        "node_count": 1,
        "binding_count": 0,
    }))
    .unwrap();
    (disk_set, manifest)
}

#[test]
fn v2_sidecar_warm_workspace_stays_fresh_on_schema_v3_upgrade() {
    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("v2-upgrade");
    let (_disk_set, manifest) = test_explicit_manifest(&ws_path, &units_path);

    // Rewrite `.plan.json` as a real pre-Slice-1 v2 sidecar (no v3 keys, no `rmc.toml` entry).
    let mut v2_value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar_path).unwrap()).unwrap();
    let v2_obj = v2_value.as_object_mut().unwrap();
    v2_obj.insert("schema".into(), serde_json::json!(2));
    v2_obj.remove("effective_settings_digest");
    v2_obj.remove("uncached_registry_derives");
    v2_obj
        .get_mut("workspace_files")
        .unwrap()
        .as_object_mut()
        .unwrap()
        .remove("rmc.toml");
    let v2_bytes = serde_json::to_vec(&v2_value).unwrap();
    let v2_text = std::str::from_utf8(&v2_bytes).unwrap();
    assert!(!v2_text.contains("effective_settings_digest"));
    assert!(!v2_text.contains("uncached_registry_derives"));
    std::fs::write(&sidecar_path, &v2_bytes).unwrap();

    let policy = BuildInputPolicy::UnitInputs(None);
    assert_eq!(
        policy.evaluate_snapshot_input_state(&workspace, artifacts.admitted_label(), &manifest),
        SnapshotInputState::Current,
        "digest-valid v2 warm workspace must stay Current on v3 binary upgrade"
    );
    for lease in [RefreshLease::ReadOnly, RefreshLease::Acquire(&artifacts)] {
        policy
            .resolve_with_lease(&workspace, artifacts.admitted_label(), lease)
            .expect("resolve_with_lease must succeed cleanly on digest-valid v2 sidecar");
    }

    // Older (`schema == 1`) and future (`schema == 4`) sidecars still fail closed with NeedsSetup.
    for bad_schema in [1u32, 4u32] {
        v2_value["schema"] = serde_json::json!(bad_schema);
        std::fs::write(&sidecar_path, serde_json::to_vec(&v2_value).unwrap()).unwrap();
        let needle = format!("unsupported plan sidecar schema {bad_schema} (expected 2..=3)");
        let state =
            policy.evaluate_snapshot_input_state(&workspace, artifacts.admitted_label(), &manifest);
        assert!(
            matches!(
                state,
                SnapshotInputState::NeedsSetup(ref setup)
                    if setup.reason.code() == "sources_changed"
                        && setup.reason.plan_trigger() == Some(needle.as_str())
            ),
            "schema {bad_schema} must fail closed with NeedsSetup: {state:?}"
        );
        let err = policy
            .resolve_with_lease(
                &workspace,
                artifacts.admitted_label(),
                RefreshLease::ReadOnly,
            )
            .unwrap_err();
        assert_eq!(err.reason.plan_trigger(), Some(needle.as_str()), "{err}");
    }
}

#[test]
fn deleted_manifest_reports_needs_setup_and_entry_point_b_checks_settings_digest() {
    use crate::static_plan_bridge::static_plan_test_hooks::{
        StaticPlanTestConfig, install, update,
    };
    use rmc_graph_build::static_plan::{
        StaticPlanOptions, compute_effective_settings_digest_for_inputs_with_env,
    };
    use rmc_graph_build::unit_walk::HostConfigScope;
    use std::collections::BTreeMap;

    let (_dir, ws_path, workspace, artifacts, units_path, sidecar_path) =
        make_sidecar_fixture("manifest-and-entry-b");
    let (disk_set, manifest) = test_explicit_manifest(&ws_path, &units_path);
    let opts = StaticPlanOptions {
        host_scope: HostConfigScope {
            cargo_home: Some(None),
            ancestor_stop: Some(ws_path.parent().unwrap().to_path_buf()),
        },
        ..Default::default()
    };
    let _hook = install(
        &workspace,
        StaticPlanTestConfig {
            options: opts.clone(),
            env: Some(BTreeMap::new()),
            ..Default::default()
        },
    );
    let mut sidecar = read_sidecar(&sidecar_path);
    sidecar.effective_settings_digest = Some(
        compute_effective_settings_digest_for_inputs_with_env(
            &workspace,
            &disk_set,
            &opts,
            &BTreeMap::new(),
        )
        .unwrap(),
    );
    write_sidecar(&sidecar_path, &sidecar);

    // 1. Entry point B validates settings digest -> drifts into warm_replan (`LockMissing`).
    let policy = BuildInputPolicy::UnitInputs(None);
    let base_options = BuildOptions::explicit(disk_set);
    update(&workspace, |cfg| {
        cfg.env = Some(BTreeMap::from([(
            "RUSTFLAGS".into(),
            "--cfg drift_b".into(),
        )]));
    });
    let retry = policy.refresh_after_inputs_changed(
        &workspace,
        artifacts.admitted_label(),
        RefreshLease::Acquire(&artifacts),
        &base_options,
        &InputsChanged::SourceNotSupplied {
            path: "src/missing.rs".into(),
        },
    );
    let RefreshRetry::SetupRequired(setup) = retry else {
        panic!("Entry point B must validate settings digest");
    };
    assert_static_plan_refused(&setup);

    // 2. Deleting root `Cargo.toml` immediately reports `NeedsSetup` (never `PlanDrift`).
    std::fs::remove_file(ws_path.join("Cargo.toml")).unwrap();
    assert!(matches!(
        policy.evaluate_snapshot_input_state(&workspace, artifacts.admitted_label(), &manifest),
        SnapshotInputState::NeedsSetup(_)
    ));
}
