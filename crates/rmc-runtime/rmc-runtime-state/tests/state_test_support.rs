// Shared runtime-state fixtures; compiled only by the state unit tests.
// rmc-boundary: legacy-cargo
use super::*;
use rmc_graph_store::{GRAPH_NATIVE_EXTRACTION_POLICY_ID, GRAPH_NATIVE_EXTRACTOR_VERSION};

pub(super) fn artifact_root() -> ArtifactRoot {
    let path = tempfile::tempdir().unwrap().keep();
    ArtifactRoot::open(&path).unwrap()
}

pub(super) fn test_runtime() -> RuntimeState {
    RuntimeState::standalone_legacy_cargo(artifact_root()).unwrap()
}

pub(super) fn workspace_node(id: rmc_graph_model::NodeId) -> rmc_graph_model::Node {
    rmc_graph_model::Node {
        id,
        kind: rmc_graph_model::NodeKind::Workspace,
        display_name: "workspace".to_string(),
        qualified_name: "workspace".to_string(),
        crate_id: None,
        parent_id: None,
        item_kind: None,
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: None,
        attributes: Vec::new(),
        crate_target_kind: None,
    }
}

pub(super) struct MutationFixture {
    pub(super) _temp: tempfile::TempDir,
    pub(super) workspace: PathBuf,
    /// The runtime's artifact root (graph store and transaction journal), beside the workspace.
    #[cfg(feature = "rust-edit")]
    pub(super) artifacts: PathBuf,
    #[cfg(feature = "rust-edit")]
    pub(super) source: PathBuf,
    pub(super) runtime: RuntimeState,
    #[cfg(feature = "rust-edit")]
    pub(super) op: EditVerb,
}

fn create_workspace_tempdir(
    subdir: &str,
    prefix: &str,
    cargo_toml: &str,
    lib_src: &str,
) -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../target")
        .join(subdir);
    std::fs::create_dir_all(&base).unwrap();
    let temp = tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(std::fs::canonicalize(&base).unwrap())
        .unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let (workspace, artifacts) = (root.join("ws"), root.join("artifacts"));
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), cargo_toml).unwrap();
    std::fs::write(workspace.join("src/lib.rs"), lib_src).unwrap();
    (temp, root, workspace, artifacts)
}

pub(super) fn mutation_fixture() -> MutationFixture {
    let original = "pub fn value() -> i32 { 1 }\n";
    let (temp, _root, workspace, artifacts) = create_workspace_tempdir(
        "runtime-mutation-tests",
        "mut-",
        "[package]\nname=\"mutation_fixture\"\nversion=\"0.0.0\"\nedition=\"2021\"\n[workspace]\n",
        original,
    );
    #[cfg(feature = "rust-edit")]
    let source = workspace.join("src/lib.rs");
    let workspace_id = rmc_graph_model::NodeId::from_components(&["workspace"]);
    let crate_id = rmc_graph_model::NodeId::from_components(&["crate"]);
    let module_id = rmc_graph_model::NodeId::from_components(&["module"]);
    let item_id = rmc_graph_model::NodeId::from_components(&["value"]);
    let node = |id,
                kind,
                name: &str,
                qualified: &str,
                parent: Option<rmc_graph_model::NodeId>,
                item_kind: Option<rmc_graph_model::ItemKind>,
                span: Option<(u32, u32)>| rmc_graph_model::Node {
        id,
        kind,
        display_name: name.into(),
        qualified_name: qualified.into(),
        crate_id: Some(crate_id),
        parent_id: parent,
        item_kind,
        file: span.map(|_| "src/lib.rs".into()),
        span,
        module_source_file: (kind == rmc_graph_model::NodeKind::Module)
            .then(|| "src/lib.rs".into()),
        module_child_dir: (kind == rmc_graph_model::NodeKind::Module).then(|| "src".into()),
        visibility: Some("pub".into()),
        attributes: Vec::new(),
        crate_target_kind: (kind == rmc_graph_model::NodeKind::Crate).then(|| "lib".into()),
    };
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert(workspace_id, workspace_node(workspace_id));
    nodes.insert(
        crate_id,
        node(
            crate_id,
            rmc_graph_model::NodeKind::Crate,
            "mutation_fixture",
            "mutation_fixture",
            Some(workspace_id),
            None,
            None,
        ),
    );
    nodes.insert(
        module_id,
        node(
            module_id,
            rmc_graph_model::NodeKind::Module,
            "mutation_fixture",
            "mutation_fixture",
            Some(crate_id),
            None,
            Some((0, original.len() as u32)),
        ),
    );
    nodes.insert(
        item_id,
        node(
            item_id,
            rmc_graph_model::NodeKind::Item,
            "value",
            "mutation_fixture::value",
            Some(module_id),
            Some(rmc_graph_model::ItemKind::Function),
            Some((0, original.len() as u32 - 1)),
        ),
    );
    let model = rmc_graph_model::ExtractionModel {
        workspace_root: workspace.clone(),
        workspace_hash: rmc_graph_model::workspace_hash(&workspace),
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: vec![
            (workspace_id, crate_id),
            (crate_id, module_id),
            (module_id, item_id),
        ],
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let runtime =
        RuntimeState::standalone_legacy_cargo(ArtifactRoot::open(&artifacts).unwrap()).unwrap();
    let workspace_fs = runtime.admit_workspace(&workspace).unwrap();
    let graph_store = runtime.workspace_graph_store(&workspace_fs).unwrap();
    let fingerprint = rmc_graph_store::compute_fingerprint(&workspace_fs).unwrap();
    rmc_graph_store::persist_complete_synthetic_model_with_editions(
        &graph_store,
        &fingerprint,
        &model,
        std::collections::BTreeMap::from([("src/lib.rs".into(), "2021".into())]),
        GRAPH_NATIVE_EXTRACTOR_VERSION,
        "none: synthetic model",
        GRAPH_NATIVE_EXTRACTION_POLICY_ID,
    )
    .unwrap();
    MutationFixture {
        _temp: temp,
        workspace,
        #[cfg(feature = "rust-edit")]
        artifacts,
        #[cfg(feature = "rust-edit")]
        source,
        runtime,
        #[cfg(feature = "rust-edit")]
        op: EditVerb::ModifyBody {
            target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::value".into()),
            replacement_body: "{ 2 }".into(),
        },
    }
}

#[cfg(feature = "rust-edit")]
pub(super) fn assert_no_write(fixture: &MutationFixture, original: &[u8]) {
    assert_eq!(std::fs::read(&fixture.source).unwrap(), original);
    assert_no_residue(fixture);
}

/// Every file below `root` (directories are walked, not listed).
#[cfg(feature = "rust-edit")]
fn files_below(root: &Path) -> Vec<PathBuf> {
    let (mut files, mut pending) = (Vec::new(), vec![root.to_path_buf()]);
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                pending.push(path)
            } else {
                files.push(path)
            }
        }
    }
    files
}

/// No transaction residue (review R2 finding 7): no file under the journal of the runtime's
/// real artifact root, nothing left to recover, and no `.rmc-txn-*` stage or rollback sibling
/// (file or directory) anywhere in the workspace.
#[cfg(feature = "rust-edit")]
pub(super) fn assert_no_residue(fixture: &MutationFixture) {
    let journal = files_below(&fixture.artifacts.join(".rmc-journal"));
    assert!(journal.is_empty(), "journal residue: {journal:?}");
    let workspace_fs = fixture.runtime.admit_workspace(&fixture.workspace).unwrap();
    assert!(
        !rmc_edit_driver::recover_workspace_journal(&workspace_fs, fixture.runtime.artifact_root())
            .unwrap(),
        "nothing to recover"
    );
    let mut pending = vec![fixture.workspace.clone()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            assert!(
                !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".rmc-txn-"),
                "stage residue: {}",
                path.display()
            );
            if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                pending.push(path);
            }
        }
    }
}

#[cfg(feature = "rust-edit")]
pub(super) fn rename_value() -> EditVerb {
    EditVerb::Rename {
        target: rmc_edit_driver::VerbTarget::Qualified("mutation_fixture::value".into()),
        new_name: "renamed".into(),
    }
}

#[cfg(feature = "rust-edit")]
pub(super) struct StaticEditFixture {
    pub(super) _temp: tempfile::TempDir,
    pub(super) _hook: rmc_runtime_context::static_plan_test_hooks::StaticPlanTestGuard,
    pub(super) workspace: PathBuf,
    pub(super) expected_inputs: PathBuf,
    pub(super) runtime: RuntimeState,
    pub(super) op: EditVerb,
}

#[cfg(feature = "rust-edit")]
pub(super) async fn static_plan_edit_fixture(tag: &str) -> StaticEditFixture {
    use rmc_graph_build::static_plan::StaticPlanOptions;
    use rmc_graph_build::unit_walk::HostConfigScope;
    use rmc_runtime_context::static_plan_test_hooks::{StaticPlanTestConfig, install};

    let (temp, root, ws, art) = create_workspace_tempdir(
        "test-data/runtime-state-static",
        tag,
        "[workspace]\n[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        "pub fn value() -> i32 { 1 }\n",
    );
    std::fs::write(
        ws.join("Cargo.lock"),
        "version = 4\n[[package]]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let runtime = RuntimeState::standalone_with_input_policy(
        ArtifactRoot::open(&art).unwrap(),
        BuildInputPolicy::UnitInputs(None),
    )
    .unwrap();
    let ws_fs = runtime.admit_workspace(&ws).unwrap();
    let hook = install(
        &ws_fs,
        StaticPlanTestConfig {
            options: StaticPlanOptions {
                host_scope: HostConfigScope {
                    cargo_home: Some(None),
                    ancestor_stop: Some(root),
                },
                ..Default::default()
            },
            env: Some(std::collections::BTreeMap::new()),
            ..Default::default()
        },
    );
    let ready = runtime
        .ensure_graph_ready(&ws_fs, &ws, false, None)
        .await
        .unwrap();
    assert!(matches!(ready, EnsureGraphReady::Ready { .. }));
    let expected_inputs = runtime
        .build_input_policy()
        .expected_path(&ws_fs, &art)
        .unwrap();
    StaticEditFixture {
        _temp: temp,
        _hook: hook,
        workspace: ws,
        expected_inputs,
        runtime,
        op: EditVerb::ModifyBody {
            target: rmc_edit_driver::VerbTarget::Qualified("demo::value".into()),
            replacement_body: "{ 2 }".into(),
        },
    }
}
