use super::*;

impl<'snap> EmbeddingRenderContext<'snap> {
    #[cfg(test)]
    pub(super) fn with_staged_split_units(mut self, enabled: bool) -> Self {
        self.emit_split_units = enabled;
        self
    }

    #[cfg(test)]
    pub(super) fn render_for_test(&self, node: &Node, source: &str) -> Vec<EmbeddingInput> {
        self.render_node(None, node, source).unwrap()
    }
}
use rmc_graph_model::{ExtractionModel, GenericBound, Param, StaticMetadata, workspace_hash};
use rmc_graph_store::{open_current, persist_complete_synthetic_model, test_graph_store};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEST_FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

struct RenderFixture {
    workspace_root: PathBuf,
    data_root: PathBuf,
    snap: OpenedSnapshot,
    nodes: HashMap<&'static str, NodeId>,
}

impl Drop for RenderFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.data_root);
        let _ = fs::remove_dir_all(&self.workspace_root);
    }
}

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|instant| instant.as_nanos())
        .unwrap_or(0);
    let unique = TEST_FIXTURE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let mut path = std::env::temp_dir();
    path.push(format!("{prefix}-{}-{}-{}", process::id(), nanos, unique));
    fs::create_dir_all(&path).unwrap();
    path
}

pub(super) fn test_node(
    id_label: &str,
    kind: NodeKind,
    item_kind: Option<ItemKind>,
    display_name: &str,
    qualified_name: &str,
    parent_id: Option<NodeId>,
    file: Option<&str>,
    span: Option<(u32, u32)>,
) -> (NodeId, Node) {
    let id = NodeId::from_components(&["render", id_label]);
    (
        id,
        Node {
            id,
            kind,
            display_name: display_name.to_string(),
            qualified_name: qualified_name.to_string(),
            crate_id: None,
            parent_id,
            item_kind,
            file: file.map(str::to_string),
            span,
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    )
}

fn span_of(source: &str, needle: &str) -> (u32, u32) {
    let start = source.find(needle).expect("needle in fixture");
    (start as u32, (start + needle.len()) as u32)
}

fn render_fixture() -> RenderFixture {
    let workspace_root = temp_dir("rmc-graph-render");
    let data_root = workspace_root.join("graphs");
    let source = r#"/// Computes whether the value is positive.
#[must_use]
pub async fn compute(value: u32) -> bool { value > 0 }

pub enum State {
    Ready { hidden: HiddenField },
    Waiting(u64),
}

pub static mut CACHE: OnceLock<String> = OnceLock::new();
"#;
    let source_path = workspace_root.join("src/lib.rs");
    fs::create_dir_all(source_path.parent().expect("source parent")).unwrap();
    fs::write(&source_path, source).unwrap();

    let workspace_id = NodeId::from_components(&["render", "workspace"]);
    let crate_id = NodeId::from_components(&["render", "crate"]);
    let module_id = NodeId::from_components(&["render", "module"]);
    let mut nodes = BTreeMap::new();
    nodes.insert(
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
    );
    nodes.insert(
        crate_id,
        Node {
            id: crate_id,
            kind: NodeKind::Crate,
            display_name: "demo".to_string(),
            qualified_name: "demo".to_string(),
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
    );
    nodes.insert(
        module_id,
        Node {
            id: module_id,
            kind: NodeKind::Module,
            display_name: "demo".to_string(),
            qualified_name: "demo".to_string(),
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
    );

    let fn_span = span_of(
        source,
        "/// Computes whether the value is positive.\n#[must_use]\npub async fn compute(value: u32) -> bool { value > 0 }",
    );
    let (compute_id, mut compute) = test_node(
        "compute",
        NodeKind::Item,
        Some(ItemKind::Function),
        "compute",
        "demo::compute",
        Some(module_id),
        Some("src/lib.rs"),
        Some(fn_span),
    );
    compute.crate_id = Some(crate_id);
    compute.attributes = vec![
        "/// Computes whether the value is positive.".to_string(),
        "#[must_use]".to_string(),
    ];
    nodes.insert(compute_id, compute);

    let enum_span = span_of(
        source,
        "pub enum State {\n    Ready { hidden: HiddenField },\n    Waiting(u64),\n}",
    );
    let (state_id, mut state) = test_node(
        "state",
        NodeKind::Item,
        Some(ItemKind::Enum),
        "State",
        "demo::State",
        Some(module_id),
        Some("src/lib.rs"),
        Some(enum_span),
    );
    state.crate_id = Some(crate_id);
    nodes.insert(state_id, state);

    let ready_span = span_of(source, "Ready { hidden: HiddenField }");
    let (ready_id, mut ready) = test_node(
        "ready",
        NodeKind::Item,
        Some(ItemKind::EnumVariant),
        "Ready",
        "demo::State::Ready",
        Some(state_id),
        Some("src/lib.rs"),
        Some(ready_span),
    );
    ready.crate_id = Some(crate_id);
    nodes.insert(ready_id, ready);

    let waiting_span = span_of(source, "Waiting(u64)");
    let (waiting_id, mut waiting) = test_node(
        "waiting",
        NodeKind::Item,
        Some(ItemKind::EnumVariant),
        "Waiting",
        "demo::State::Waiting",
        Some(state_id),
        Some("src/lib.rs"),
        Some(waiting_span),
    );
    waiting.crate_id = Some(crate_id);
    nodes.insert(waiting_id, waiting);

    let static_span = span_of(
        source,
        "pub static mut CACHE: OnceLock<String> = OnceLock::new();",
    );
    let (cache_id, mut cache) = test_node(
        "cache",
        NodeKind::Item,
        Some(ItemKind::Static),
        "CACHE",
        "demo::CACHE",
        Some(module_id),
        Some("src/lib.rs"),
        Some(static_span),
    );
    cache.crate_id = Some(crate_id);
    nodes.insert(cache_id, cache);

    let model = ExtractionModel {
        workspace_root: workspace_root.clone(),
        workspace_hash: workspace_hash(&workspace_root),
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: Vec::new(),
        contains: vec![
            (workspace_id, crate_id),
            (crate_id, module_id),
            (module_id, compute_id),
            (module_id, state_id),
            (state_id, ready_id),
            (state_id, waiting_id),
            (module_id, cache_id),
        ],
        signatures: vec![(
            compute_id,
            FunctionSignature {
                is_async: true,
                self_param: None,
                params: vec![Param {
                    name: "value".to_string(),
                    ty: "u32".to_string(),
                    by_ref: false,
                    mutability: false,
                }],
                return_type: "bool".to_string(),
                generics: vec![GenericBound {
                    name: "T".to_string(),
                    bounds: vec!["Send".to_string()],
                }],
            },
        )],
        statics: vec![(
            cache_id,
            StaticMetadata {
                type_string: "OnceLock<String>".to_string(),
                is_mut: true,
            },
        )],
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };

    let store = test_graph_store(&data_root, &workspace_root).unwrap();
    persist_complete_synthetic_model(&store, "render-input-test", &model).unwrap();
    let snap = open_current(&store).unwrap().unwrap();
    let nodes = HashMap::from([
        ("compute", compute_id),
        ("state", state_id),
        ("ready", ready_id),
        ("cache", cache_id),
    ]);
    RenderFixture {
        workspace_root,
        data_root,
        snap,
        nodes,
    }
}

fn render_node(fixture: &RenderFixture, key: &str, max_len: usize) -> Vec<EmbeddingInput> {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let mut backend = backend;
    backend.max_len = max_len;
    let ctx = EmbeddingRenderContext::from_snapshot(&fixture.snap, &backend);
    let rtxn = fixture.snap.read_txn().unwrap();
    let node = fixture
        .snap
        .node_by_id(&rtxn, *fixture.nodes.get(key).expect("node key"))
        .unwrap()
        .unwrap();
    ctx.embedding_inputs(&rtxn, &node).unwrap()
}

#[test]
fn callable_render_includes_qualified_signature_docs_and_body() {
    let fixture = render_fixture();
    let inputs = render_node(&fixture, "compute", 512);

    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].unit_kind, EmbeddingUnitKind::Body);
    assert_eq!(inputs[0].unit_ordinal, EMBEDDING_UNIT_ORDINAL_V1);
    assert_eq!(inputs[0].split_part, 0);
    assert_eq!(inputs[0].split_total, 1);
    assert!(!inputs[0].truncated);
    assert!(inputs[0].text.contains("qualified_name: demo::compute"));
    assert!(
        inputs[0]
            .text
            .contains("signature: pub async fn compute<T: Send>(value: u32) -> bool"),
        "{}",
        inputs[0].text
    );
    assert!(
        inputs[0]
            .text
            .contains("/// Computes whether the value is positive.")
    );
    assert!(inputs[0].text.contains("#[must_use]"));
    assert!(inputs[0].text.contains("body:"));
    assert!(inputs[0].text.contains("value > 0"));
    assert_eq!(inputs[0].input_hash, input_hash(&inputs[0].text));

    // kNN fix 5.3: callables emit a second body-free summary unit (`Signature` at `u16::MAX`).
    let summary = &inputs[1];
    assert_eq!(summary.unit_kind, EmbeddingUnitKind::Signature);
    assert_eq!(summary.unit_ordinal, CALLABLE_SUMMARY_UNIT_ORDINAL);
    assert_eq!(summary.split_part, 0);
    assert_eq!(summary.split_total, 1);
    assert!(!summary.truncated);
    assert!(summary.text.contains("qualified_name: demo::compute"));
    assert!(summary.text.contains("name_words: compute"));
    assert!(summary.text.contains("path_words: demo compute"));
    assert!(summary.text.contains("item_kind: Function"));
    assert!(
        summary
            .text
            .contains("parent_context: workspace -> crate demo -> module demo")
    );
    assert!(
        summary
            .text
            .contains("/// Computes whether the value is positive.")
    );
    assert!(summary.text.contains("#[must_use]"));
    assert!(
        summary
            .text
            .contains("signature: pub async fn compute<T: Send>(value: u32) -> bool"),
        "{}",
        summary.text
    );
    assert!(!summary.text.contains("body:"), "{}", summary.text);
    assert!(!summary.text.contains("value > 0"), "{}", summary.text);
    assert_eq!(summary.input_hash, input_hash(&summary.text));
    assert_ne!(summary.input_hash, inputs[0].input_hash);

    let other = render_fixture();
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let context = EmbeddingRenderContext::from_snapshot(&fixture.snap, &backend);
    let first_txn = fixture.snap.read_txn().unwrap();
    let node = first_txn
        .node(*fixture.nodes.get("compute").unwrap())
        .unwrap()
        .unwrap();
    let other_txn = other.snap.read_txn().unwrap();
    let error = context
        .embedding_inputs(&other_txn, &node)
        .expect_err("render context must refuse another snapshot's transaction");
    assert!(error.to_string().contains("different snapshot"));
}

#[test]
fn callable_summary_splits_snake_and_camel_names_and_excludes_body() {
    let (_, mut method) = test_node(
        "render_callable",
        NodeKind::Item,
        Some(ItemKind::Method),
        "render_callable",
        "rmc_graph_similarity_embeddings::input::EmbeddingRenderContext<'snap>::render_callable",
        None,
        Some("src/input.rs"),
        Some((0, 64)),
    );
    method.attributes = vec!["/// Render a callable body.".to_string()];
    let source =
        "fn render_callable(&self) -> String { let secret_body_token = 99; String::new() }";
    let inputs = embedding_inputs(&method, source);

    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0].unit_kind, EmbeddingUnitKind::Body);
    assert_eq!(inputs[0].unit_ordinal, EMBEDDING_UNIT_ORDINAL_V1);
    assert!(inputs[0].text.contains("secret_body_token"));

    assert_eq!(inputs[1].unit_kind, EmbeddingUnitKind::Signature);
    assert_eq!(inputs[1].unit_ordinal, CALLABLE_SUMMARY_UNIT_ORDINAL);
    assert!(inputs[1].text.contains("name_words: render callable"));
    assert!(inputs[1].text.contains(
        "path_words: rmc graph similarity embeddings input embedding render context render callable"
    ));
    assert!(inputs[1].text.contains("/// Render a callable body."));
    assert!(
        inputs[1]
            .text
            .contains("signature: fn render_callable(&self) -> String")
    );
    assert!(!inputs[1].text.contains("secret_body_token"));
}

#[test]
fn type_render_lists_variant_names_without_expanded_body() {
    let fixture = render_fixture();
    let inputs = render_node(&fixture, "state", 512);

    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].unit_kind, EmbeddingUnitKind::Signature);
    assert!(inputs[0].text.contains("qualified_name: demo::State"));
    assert!(
        inputs[0]
            .text
            .contains("declaration: pub enum State { ... }")
    );
    assert!(inputs[0].text.contains("- EnumVariant Ready"));
    assert!(inputs[0].text.contains("- EnumVariant Waiting"));
    assert!(
        !inputs[0].text.contains("HiddenField"),
        "{}",
        inputs[0].text
    );
}

#[test]
fn value_render_includes_parent_context_and_static_metadata() {
    let fixture = render_fixture();
    let inputs = render_node(&fixture, "cache", 512);

    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].unit_kind, EmbeddingUnitKind::Signature);
    assert!(inputs[0].text.contains("qualified_name: demo::CACHE"));
    assert!(
        inputs[0]
            .text
            .contains("parent_context: workspace -> crate demo -> module demo")
    );
    assert!(
        inputs[0]
            .text
            .contains("static_metadata: pub static mut CACHE: OnceLock<String>")
    );
    assert!(
        inputs[0]
            .text
            .contains("declaration: pub static mut CACHE: OnceLock<String> = OnceLock::new();")
    );
}

#[test]
fn trims_empty_slice_to_none() {
    let (_, node) = test_node(
        "empty",
        NodeKind::Item,
        Some(ItemKind::Function),
        "empty",
        "pkg::empty",
        None,
        Some("src/lib.rs"),
        Some((0, 0)),
    );

    let inputs = embedding_inputs(&node, " \n   ");
    assert!(inputs.is_empty());
}
