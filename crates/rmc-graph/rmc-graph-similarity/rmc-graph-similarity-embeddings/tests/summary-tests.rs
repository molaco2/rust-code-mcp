//! Unit tests for zero-vector-decode snapshot embedding coverage summaries.

use super::*;
use rmc_graph_model::{
    EMBEDDING_UNIT_ORDINAL_V1, EmbeddingRecord, ExtractionModel, ItemKind, Node, NodeKind,
    workspace_hash,
};
use rmc_graph_store::{open_current, persist_complete_synthetic_model, test_graph_store};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static FIXTURE_SEQ: AtomicUsize = AtomicUsize::new(0);

struct SummaryFixture {
    workspace_root: PathBuf,
    snap: OpenedSnapshot,
    node_id: NodeId,
}

impl Drop for SummaryFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.workspace_root);
    }
}

impl SummaryFixture {
    fn new(source: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seq = FIXTURE_SEQ.fetch_add(1, Ordering::SeqCst);
        let base = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|dir| dir.join("Cargo.lock").is_file())
            .unwrap()
            .join("target/test-data");
        let workspace_root = base.join(format!("rmc-summary-{}-{nanos}-{seq}", std::process::id()));
        let data_root = workspace_root.join("graphs");
        fs::create_dir_all(workspace_root.join("src")).unwrap();
        fs::write(workspace_root.join("src/lib.rs"), source).unwrap();

        let node_id = NodeId::from_components(&["workspace", "crate", "item"]);
        let model = build_model(&workspace_root, source.len() as u32, node_id);
        let store = test_graph_store(&data_root, &workspace_root).unwrap();
        persist_complete_synthetic_model(&store, "summary-test-fp", &model).unwrap();
        let snap = open_current(&store).unwrap().unwrap();
        Self {
            workspace_root,
            snap,
            node_id,
        }
    }

    fn write_inputs(&self, backend: &EmbeddingBackend, inputs: &[EmbeddingInput], dim: usize) {
        let rows: Vec<_> = inputs
            .iter()
            .map(|input| {
                (
                    self.node_id,
                    EmbeddingRecord {
                        input_hash: input.input_hash,
                        embedder_version: backend.identity(),
                        input_policy_version: INPUT_POLICY_VERSION,
                        unit_kind: input.unit_kind,
                        unit_ordinal: input.unit_ordinal,
                        split_part: input.split_part,
                        split_total: input.split_total,
                        truncated: input.truncated,
                        vector: vec![0.0; dim],
                        generated_at_unix: 0,
                    },
                )
            })
            .collect();
        self.snap.write_embeddings(&rows).unwrap();
    }
}

fn build_model(workspace_root: &Path, source_len: u32, node_id: NodeId) -> ExtractionModel {
    let ws_id = NodeId::from_components(&["workspace"]);
    let crate_id = NodeId::from_components(&["workspace", "crate"]);
    let mod_id = NodeId::from_components(&["workspace", "crate", "mod"]);
    let base = |id, kind, name: &str, parent| Node {
        id,
        kind,
        display_name: name.into(),
        qualified_name: name.into(),
        crate_id: (kind != NodeKind::Workspace).then_some(crate_id),
        parent_id: parent,
        item_kind: None,
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: None,
        attributes: Vec::new(),
        crate_target_kind: None,
    };
    let mut krate = base(crate_id, NodeKind::Crate, "crate", Some(ws_id));
    krate.crate_target_kind = Some("lib".into());
    let mut module = base(mod_id, NodeKind::Module, "crate", Some(crate_id));
    (module.file, module.span) = (Some("src/lib.rs".into()), Some((0, source_len)));
    (module.module_source_file, module.module_child_dir) =
        (Some("src/lib.rs".into()), Some("src".into()));
    let mut item = base(node_id, NodeKind::Item, "ws::crate::item", Some(mod_id));
    item.item_kind = Some(ItemKind::Function);
    (item.file, item.span) = (Some("src/lib.rs".into()), Some((0, source_len)));
    let nodes = BTreeMap::from([
        (ws_id, base(ws_id, NodeKind::Workspace, "ws", None)),
        (crate_id, krate),
        (mod_id, module),
        (node_id, item),
    ]);
    ExtractionModel {
        workspace_root: workspace_root.to_path_buf(),
        workspace_hash: workspace_hash(workspace_root),
        workspace_id: ws_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: vec![(ws_id, crate_id), (crate_id, mod_id), (mod_id, node_id)],
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    }
}

#[test]
fn summarizes_empty_complete_partial_and_unknown_embedders() {
    let fixture = SummaryFixture::new("pub fn answer() -> i32 { 42 }\n");
    let cpu = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let gpu = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();

    let empty = summarize_snapshot_embeddings(&fixture.snap).unwrap();
    assert_eq!(empty.total_eligible_items, 1);
    assert!(empty.embedders.is_empty());
    assert_eq!(
        count_profile_rows_for_backend(&fixture.snap, &cpu).unwrap(),
        (0, 1)
    );

    let render = |backend: &EmbeddingBackend| {
        let ctx = EmbeddingRenderContext::from_snapshot(&fixture.snap, backend);
        let rtxn = fixture.snap.read_txn().unwrap();
        let node = rtxn.node(fixture.node_id).unwrap().unwrap();
        ctx.embedding_inputs(&rtxn, &node).unwrap()
    };
    let cpu_inputs = render(&cpu);
    let gpu_inputs = render(&gpu);
    fixture.write_inputs(&cpu, &cpu_inputs, cpu.dim());
    fixture.write_inputs(&gpu, &gpu_inputs[..1], gpu.dim());
    fixture
        .snap
        .write_embeddings(&[(
            fixture.node_id,
            EmbeddingRecord {
                input_hash: [7; 16],
                embedder_version: "legacy:unknown:embedder".to_string(),
                input_policy_version: INPUT_POLICY_VERSION,
                unit_kind: EmbeddingUnitKind::Body,
                unit_ordinal: EMBEDDING_UNIT_ORDINAL_V1,
                split_part: 0,
                split_total: 1,
                truncated: false,
                vector: vec![0.1; 8],
                generated_at_unix: 0,
            },
        )])
        .unwrap();

    let summary = summarize_snapshot_embeddings(&fixture.snap).unwrap();
    assert_eq!(summary.total_eligible_items, 1);
    let cpu_entry = &summary.embedders[&cpu.identity()];
    assert_eq!(cpu_entry.profile.as_deref(), Some("local-cpu-small"));
    assert_eq!(cpu_entry.units, cpu_inputs.len() as u64);
    assert_eq!(cpu_entry.embedded_items, Some(1));
    assert_eq!(summary.embedders[&gpu.identity()].embedded_items, Some(0));
    assert_eq!(
        summary.embedders["legacy:unknown:embedder"].embedded_items,
        None
    );
    assert_eq!(
        count_profile_rows_for_backend(&fixture.snap, &cpu).unwrap(),
        (1, 1)
    );
    assert_eq!(
        count_profile_rows_for_backend(&fixture.snap, &gpu).unwrap(),
        (0, 1)
    );
}
