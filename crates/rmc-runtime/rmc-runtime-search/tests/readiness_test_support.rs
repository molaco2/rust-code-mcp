// Shared synthetic readiness fixtures; only unit tests and the test-support feature use this file.
use crate::project_paths::ProjectPaths;
use crate::readiness::{ReadinessEvidence, SessionEvidence};
use crate::{BuildInputPolicy, WorkspaceLockGuard};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{ExtractionModel, ItemKind, Node, NodeId, NodeKind, workspace_hash};
use rmc_graph_store::{
    WorkspaceGraphStore, open_current, persist_complete_synthetic_model, test_graph_store,
};
use rmc_workspace_fs::{ArtifactFs, ArtifactRoot};
use std::collections::BTreeMap;

pub async fn evidence_guard(store: &WorkspaceGraphStore) -> WorkspaceLockGuard {
    let workspace = store.workspace();
    crate::WorkspaceLockRegistry::new()
        .lock_shared_root(&workspace, workspace.admitted_label())
        .await
}

/// Observe on the test thread while the caller retains the exact acquisition.
pub fn observe_evidence<'g>(
    guard: &'g WorkspaceLockGuard,
    store: &WorkspaceGraphStore,
    paths: &ProjectPaths,
    artifacts: &ArtifactFs,
) -> ReadinessEvidence<'g> {
    ReadinessEvidence::observe_store(
        guard,
        store,
        Some((paths, artifacts, &BuildInputPolicy::default())),
        SessionEvidence::fresh(),
    )
}

pub fn single_item_model(
    workspace_root: &std::path::Path,
    source_len: u32,
    item_id: NodeId,
    item_name: &str,
) -> ExtractionModel {
    let workspace_id = NodeId::from_components(&["workspace"]);
    let crate_id = NodeId::from_components(&["workspace", "crate"]);
    let module_id = NodeId::from_components(&["workspace", "crate", "module"]);
    let nodes = BTreeMap::from([
        (
            workspace_id,
            Node {
                id: workspace_id,
                kind: NodeKind::Workspace,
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
            },
        ),
        (
            crate_id,
            Node {
                id: crate_id,
                kind: NodeKind::Crate,
                display_name: "crate".to_string(),
                qualified_name: "crate".to_string(),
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
        ),
        (
            module_id,
            Node {
                id: module_id,
                kind: NodeKind::Module,
                display_name: "crate".to_string(),
                qualified_name: "crate".to_string(),
                crate_id: Some(crate_id),
                parent_id: Some(crate_id),
                item_kind: None,
                file: Some("src/lib.rs".to_string()),
                span: Some((0, source_len)),
                module_source_file: Some("src/lib.rs".to_string()),
                module_child_dir: Some("src".to_string()),
                visibility: Some("pub".to_string()),
                attributes: Vec::new(),
                crate_target_kind: None,
            },
        ),
        (
            item_id,
            Node {
                id: item_id,
                kind: NodeKind::Item,
                display_name: item_name.to_string(),
                qualified_name: format!("crate::{item_name}"),
                crate_id: Some(crate_id),
                parent_id: Some(module_id),
                item_kind: Some(ItemKind::Function),
                file: Some("src/lib.rs".to_string()),
                span: Some((0, source_len)),
                module_source_file: None,
                module_child_dir: None,
                visibility: Some("pub".to_string()),
                attributes: Vec::new(),
                crate_target_kind: None,
            },
        ),
    ]);
    ExtractionModel {
        workspace_root: workspace_root.to_path_buf(),
        workspace_hash: workspace_hash(workspace_root),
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
    }
}

/// A fresh synthetic snapshot of a one-file workspace (`crate::<item>`), published with the
/// workspace's real fingerprint, under a separate artifact root.
pub struct EvidenceFixture {
    pub workspace: tempfile::TempDir,
    pub _artifacts: tempfile::TempDir,
    pub store: WorkspaceGraphStore,
    pub artifact_root: ArtifactFs,
    pub paths: ProjectPaths,
    pub backend: EmbeddingBackend,
}

impl EvidenceFixture {
    pub fn new() -> Self {
        let workspace = tempfile::TempDir::new().expect("workspace");
        std::fs::create_dir_all(workspace.path().join("src")).unwrap();
        std::fs::write(
            workspace.path().join("src/lib.rs"),
            "pub fn answer() -> i32 { 42 }\n",
        )
        .unwrap();
        let artifacts = tempfile::TempDir::new().expect("artifacts");
        let store = test_graph_store(artifacts.path(), workspace.path()).unwrap();
        let artifact_root = ArtifactRoot::open(artifacts.path()).unwrap().handle();
        let backend = EmbeddingBackend::default();
        let paths = ProjectPaths::from_directory(workspace.path(), &backend);
        let fixture = Self {
            workspace,
            _artifacts: artifacts,
            store,
            artifact_root,
            paths,
            backend,
        };
        fixture.publish("answer");
        fixture
    }

    /// Publish a snapshot whose one item is `crate::<item>`; returns its graph id.
    pub fn publish(&self, item: &str) -> String {
        let fingerprint = rmc_graph_store::compute_fingerprint(&self.store.workspace()).unwrap();
        let model = single_item_model(
            self.workspace.path(),
            29,
            NodeId::from_components(&["workspace", "crate", item]),
            item,
        );
        persist_complete_synthetic_model(&self.store, &fingerprint, &model)
            .unwrap()
            .graph_id
    }

    /// A BM25 index of the workspace stamped with the current CURRENT.
    pub async fn index_with_current(&self) {
        let snapshot = open_current(&self.store).unwrap().expect("CURRENT");
        let tantivy_root = self
            .artifact_root
            .create_subroot(&self.paths.tantivy_rel)
            .unwrap()
            .handle();
        let mut indexer = rmc_indexing::indexing::UnifiedIndexer::for_bm25(
            std::path::Path::new("unused"),
            tantivy_root,
            None,
        )
        .await
        .expect("create tantivy index");
        indexer
            .index_workspace_with_snapshot(&self.store.workspace(), Some(&snapshot), true)
            .await
            .expect("index with CURRENT");
    }

    pub async fn guard(&self) -> WorkspaceLockGuard {
        evidence_guard(&self.store).await
    }

    pub fn evidence<'g>(&self, guard: &'g WorkspaceLockGuard) -> ReadinessEvidence<'g> {
        observe_evidence(guard, &self.store, &self.paths, &self.artifact_root)
    }
}
