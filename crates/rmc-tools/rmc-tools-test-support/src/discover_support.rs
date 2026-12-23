// rmc-boundary: legacy-cargo
use rmc_graph_model::{FunctionSignature, ItemKind, Node, NodeId, NodeKind};
use rmc_graph_query::model::CrateMetric;
use rmc_runtime::project_paths::ProjectPaths;
use rmc_runtime::readiness::{ReadinessEvidence, SessionEvidence, SessionSource};
use rmc_tools_common::response::ListPage;
use rmcp::model::CallToolResult;
use std::collections::BTreeMap;
use std::path::Path;

pub fn graph_runtime() -> &'static rmc_runtime::RuntimeState {
    static RUNTIME: std::sync::OnceLock<rmc_runtime::RuntimeState> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(crate::test_runtime)
}

pub fn workspace_graph_store(root: &Path) -> rmc_graph_store::WorkspaceGraphStore {
    let workspace = graph_runtime().admit_workspace(root).unwrap();
    graph_runtime().workspace_graph_store(&workspace).unwrap()
}

/// The readiness evidence discover observes for `root` (a clean given session), under a shared
/// guard of the runtime registry; the calling test thread stands in for a blocking worker.
/// The guard is taken on a scoped thread so sync and async tests can both call this.
pub fn test_guard(root: &Path) -> rmc_runtime::WorkspaceLockGuard {
    let workspace = graph_runtime().admit_workspace(root).unwrap();
    let registry = graph_runtime().workspace_locks().clone();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(registry.lock_shared_root(&workspace, root))
            })
            .join()
            .unwrap()
    })
}

pub fn test_evidence<'g>(
    guard: &'g rmc_runtime::WorkspaceLockGuard,
    paths: &ProjectPaths,
) -> ReadinessEvidence<'g> {
    ReadinessEvidence::observe(
        graph_runtime(),
        guard,
        SessionSource::Given(SessionEvidence::fresh()),
        Some(paths),
    )
    .unwrap()
}

pub fn tantivy_exists(paths: &ProjectPaths) -> bool {
    graph_runtime()
        .artifact_root()
        .stat_optional(&paths.tantivy_rel)
        .ok()
        .flatten()
        .is_some()
}

pub fn remove_tantivy(paths: &ProjectPaths) {
    let _ = graph_runtime().remove_tantivy_root(&paths.tantivy_rel);
}

pub fn text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|content| content.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn cluster_page() -> ListPage {
    ListPage {
        offset: 0,
        limit: 50,
        summary: false,
    }
}

pub struct SnapshotCleanup {
    pub graph_store: rmc_graph_store::WorkspaceGraphStore,
}

impl Drop for SnapshotCleanup {
    fn drop(&mut self) {
        let _ = rmc_graph_store::clear_workspace_snapshots(&self.graph_store, false);
    }
}

pub fn synthetic_node_id(byte: u8) -> NodeId {
    NodeId::from_raw_bytes([byte; 32])
}

pub fn test_crate_node(byte: u8, name: &str) -> Node {
    let id = synthetic_node_id(byte);
    Node {
        id,
        kind: NodeKind::Crate,
        display_name: name.to_string(),
        qualified_name: name.to_string(),
        crate_id: Some(id),
        parent_id: None,
        item_kind: None,
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: Some("pub".to_string()),
        attributes: Vec::new(),
        crate_target_kind: Some("lib".to_string()),
    }
}

pub fn test_crate_metric(byte: u8, name: &str, afferent: u32, efferent: u32) -> CrateMetric {
    CrateMetric {
        crate_id: synthetic_node_id(byte),
        crate_name: name.to_string(),
        efferent,
        afferent,
        instability: if afferent + efferent == 0 {
            0.0
        } else {
            efferent as f64 / (afferent + efferent) as f64
        },
        abstractness: 0.25,
        item_count: 7,
    }
}

pub fn test_function_node() -> Node {
    Node {
        id: synthetic_node_id(30),
        kind: NodeKind::Item,
        display_name: "compute".to_string(),
        qualified_name: "demo::compute".to_string(),
        crate_id: Some(synthetic_node_id(31)),
        parent_id: None,
        item_kind: Some(ItemKind::Function),
        file: Some("src/lib.rs".to_string()),
        span: Some((0, 0)),
        module_source_file: None,
        module_child_dir: None,
        visibility: Some("pub".to_string()),
        attributes: vec![
            "#[inline]".to_string(),
            "/// First preview line.".to_string(),
            "/// Second preview line.".to_string(),
            "/// Third preview line should be replaced by the signature.".to_string(),
        ],
        crate_target_kind: None,
    }
}

pub fn persist_synthetic_cluster_snapshot(workspace_root: &Path) -> SnapshotCleanup {
    use rmc_graph_model::{ExtractionModel, workspace_hash};
    use rmc_graph_store::{compute_fingerprint, persist_complete_synthetic_model};

    std::fs::create_dir_all(workspace_root.join("src")).expect("create src");
    let graph_store = workspace_graph_store(workspace_root);
    let _ = rmc_graph_store::clear_workspace_snapshots(&graph_store, false);
    std::fs::write(
        workspace_root.join("Cargo.toml"),
        "[package]\nname = \"cluster-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    let source = "pub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    2\n}\n";
    std::fs::write(workspace_root.join("src/lib.rs"), source).expect("write lib.rs");

    let workspace_id = synthetic_node_id(1);
    let crate_id = synthetic_node_id(2);
    let module_id = synthetic_node_id(3);
    let alpha_id = synthetic_node_id(4);
    let beta_id = synthetic_node_id(5);
    let alpha_start = source.find("pub fn alpha").expect("alpha start") as u32;
    let alpha_end = source.find("\n\npub fn beta").expect("alpha end") as u32;
    let beta_start = source.find("pub fn beta").expect("beta start") as u32;
    let beta_end = source.len() as u32;

    let mut nodes = BTreeMap::new();
    for node in [
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "cluster-fixture-workspace".to_string(),
            qualified_name: "cluster-fixture-workspace".to_string(),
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
        },
        Node {
            id: crate_id,
            kind: NodeKind::Crate,
            display_name: "cluster_fixture".to_string(),
            qualified_name: "cluster_fixture".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(workspace_id),
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: Some("lib".to_string()),
        },
        Node {
            id: module_id,
            kind: NodeKind::Module,
            display_name: "cluster_fixture".to_string(),
            qualified_name: "cluster_fixture".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(crate_id),
            item_kind: None,
            file: Some("src/lib.rs".to_string()),
            span: Some((0, source.len() as u32)),
            module_source_file: Some("src/lib.rs".to_string()),
            module_child_dir: Some("src".to_string()),
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: alpha_id,
            kind: NodeKind::Item,
            display_name: "alpha".to_string(),
            qualified_name: "cluster_fixture::alpha".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((alpha_start, alpha_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: vec!["/// Alpha doc preview.".to_string()],
            crate_target_kind: None,
        },
        Node {
            id: beta_id,
            kind: NodeKind::Item,
            display_name: "beta".to_string(),
            qualified_name: "cluster_fixture::beta".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((beta_start, beta_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    ] {
        nodes.insert(node.id, node);
    }

    let model = ExtractionModel {
        workspace_root: workspace_root.to_path_buf(),
        workspace_hash: workspace_hash(workspace_root),
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: vec![
            (workspace_id, crate_id),
            (crate_id, module_id),
            (module_id, alpha_id),
            (module_id, beta_id),
        ],
        signatures: vec![(
            alpha_id,
            FunctionSignature {
                is_async: false,
                self_param: None,
                params: Vec::new(),
                return_type: "i32".to_string(),
                generics: Vec::new(),
            },
        )],
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let fingerprint = compute_fingerprint(&graph_store.workspace()).expect("compute fingerprint");
    persist_complete_synthetic_model(&graph_store, &fingerprint, &model)
        .expect("persist synthetic cluster snapshot");

    SnapshotCleanup { graph_store }
}
