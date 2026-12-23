use std::collections::BTreeMap;

use rmc_graph_model::{
    ExtractionModel, ItemKind, Node, NodeId, NodeKind, Usage, UsageCategory, workspace_hash,
};
use rmc_graph_store::{
    OpenedSnapshot, compute_fingerprint, open_current, persist_complete_synthetic_model,
    test_graph_store,
};

pub(crate) struct Fixture {
    _data_dir: tempfile::TempDir,
    pub(crate) workspace_root: tempfile::TempDir,
    pub(crate) snap: OpenedSnapshot,
    pub(crate) caller_id: NodeId,
    pub(crate) callee_id: NodeId,
    caller_span: (u32, u32),
    pub(crate) callee_span: (u32, u32),
    call_span: (u32, u32),
    pub(crate) source: String,
}

pub(crate) fn id(byte: u8) -> NodeId {
    NodeId::from_raw_bytes([byte; 32])
}

pub(crate) fn fixture() -> Fixture {
    build_fixture(false)
}

/// The [`fixture`] with one more item, `fixture::twin`, whose id starts with the same 8 hex
/// digits as `fixture::caller` (`04040404`), so that the prefix is ambiguous.
pub(crate) fn fixture_with_caller_twin() -> Fixture {
    build_fixture(true)
}

pub(crate) fn twin_id() -> NodeId {
    let mut bytes = [4u8; 32];
    bytes[4..].fill(0xee);
    NodeId::from_raw_bytes(bytes)
}

fn build_fixture(caller_twin: bool) -> Fixture {
    let workspace_root = tempfile::tempdir().expect("workspace tempdir");
    std::fs::write(
        workspace_root.path().join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    std::fs::create_dir_all(workspace_root.path().join("src")).expect("create src");
    let source = "pub fn caller() {\n    callee();\n}\n\npub fn callee() -> i32 {\n    let _callback = caller;\n    1\n}\n"
        .to_string();
    std::fs::write(workspace_root.path().join("src/lib.rs"), &source).expect("write lib.rs");

    let workspace_id = id(1);
    let crate_id = id(2);
    let module_id = id(3);
    let caller_id = id(4);
    let callee_id = id(5);

    let caller_start = source.find("pub fn caller").expect("caller start") as u32;
    let caller_end = source.find("\n\npub fn callee").expect("caller end") as u32;
    let callee_start = source.find("pub fn callee").expect("callee start") as u32;
    let callee_end = source.len() as u32;
    let call_start = source.find("callee();").expect("call start") as u32;
    let call_end = call_start + "callee".len() as u32;
    let value_reference_start = source
        .find("caller;\n")
        .expect("function-value reference start") as u32;
    let value_reference_end = value_reference_start + "caller".len() as u32;

    let mut nodes = BTreeMap::new();
    for node in [
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "fixture-workspace".to_string(),
            qualified_name: "fixture-workspace".to_string(),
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
            display_name: "fixture".to_string(),
            qualified_name: "fixture".to_string(),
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
            display_name: "fixture".to_string(),
            qualified_name: "fixture".to_string(),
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
            id: caller_id,
            kind: NodeKind::Item,
            display_name: "caller".to_string(),
            qualified_name: "fixture::caller".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((caller_start, caller_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: callee_id,
            kind: NodeKind::Item,
            display_name: "callee".to_string(),
            qualified_name: "fixture::callee".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((callee_start, callee_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
    ] {
        nodes.insert(node.id, node);
    }
    if caller_twin {
        let mut twin = nodes[&caller_id].clone();
        twin.id = twin_id();
        twin.display_name = "twin".to_string();
        twin.qualified_name = "fixture::twin".to_string();
        nodes.insert(twin.id, twin);
    }

    let model = ExtractionModel {
        workspace_root: workspace_root.path().to_path_buf(),
        workspace_hash: workspace_hash(workspace_root.path()),
        workspace_id,
        nodes,
        bindings: Vec::new(),
        usages: vec![
            Usage {
                target: callee_id,
                consumer_module: module_id,
                file: "src/lib.rs".to_string(),
                start: call_start,
                end: call_end,
                category: UsageCategory::Read,
                reference_kind: rmc_graph_model::ReferenceKind::DirectCall,
                consumer_function: Some(caller_id),
            },
            Usage {
                target: caller_id,
                consumer_module: module_id,
                file: "src/lib.rs".to_string(),
                start: value_reference_start,
                end: value_reference_end,
                category: UsageCategory::Read,
                reference_kind: rmc_graph_model::ReferenceKind::UnresolvedReference,
                consumer_function: Some(callee_id),
            },
        ],
        contains: vec![
            (workspace_id, crate_id),
            (crate_id, module_id),
            (module_id, caller_id),
            (module_id, callee_id),
        ]
        .into_iter()
        .chain(caller_twin.then_some((module_id, twin_id())))
        .collect(),
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };

    let data_dir = tempfile::tempdir().expect("data tempdir");
    let store = test_graph_store(data_dir.path(), workspace_root.path()).unwrap();
    let fingerprint = compute_fingerprint(&store.workspace()).expect("compute fingerprint");
    persist_complete_synthetic_model(&store, &fingerprint, &model).expect("persist model");
    let snap = open_current(&store)
        .expect("open current")
        .expect("current snapshot");

    Fixture {
        _data_dir: data_dir,
        workspace_root,
        snap,
        caller_id,
        callee_id,
        caller_span: (caller_start, caller_end),
        callee_span: (callee_start, callee_end),
        call_span: (call_start, call_end),
        source,
    }
}
