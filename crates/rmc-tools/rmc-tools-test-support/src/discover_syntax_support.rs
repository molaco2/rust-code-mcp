//! Fixtures for native syntax discovery contract tests.

use crate::discover_support::*;
use rmc_graph_model::{ItemKind, Node, NodeKind};
use std::collections::BTreeMap;
use std::path::Path;

pub fn persist_synthetic_syntax_structural_snapshot(workspace_root: &Path) -> SnapshotCleanup {
    use rmc_graph_model::{ExtractionModel, workspace_hash};
    use rmc_graph_store::{compute_fingerprint, persist_complete_synthetic_model};

    std::fs::create_dir_all(workspace_root.join("src")).expect("create src");
    let graph_store = workspace_graph_store(workspace_root);
    let _ = rmc_graph_store::clear_workspace_snapshots(&graph_store, false);
    std::fs::write(
        workspace_root.join("Cargo.toml"),
        "[package]\nname = \"syntax-fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");
    let source = "\
pub fn has_unsafe(input: &u8) -> u8 {
    unsafe { std::ptr::read_volatile(input) }
}

pub fn unbounded() {
    let (_tx, _rx) = std::sync::mpsc::channel::<u8>();
}

pub fn has_unwrap(value: Option<u8>) -> u8 {
    value.unwrap()
}

pub struct Thing;

impl Thing {
    pub fn method_unsafe(input: &u8) -> u8 {
        unsafe { std::ptr::read_volatile(input) }
    }

    pub fn method_unbounded(&self) {
        let (_tx, _rx) = std::sync::mpsc::channel::<u8>();
    }

    pub fn method_unwrap(&self, value: Option<u8>) -> u8 {
        value.unwrap()
    }
}
";
    std::fs::write(workspace_root.join("src/lib.rs"), source).expect("write lib.rs");

    let workspace_id = synthetic_node_id(10);
    let crate_id = synthetic_node_id(11);
    let module_id = synthetic_node_id(12);
    let unsafe_id = synthetic_node_id(13);
    let channel_id = synthetic_node_id(14);
    let unwrap_id = synthetic_node_id(15);
    let thing_id = synthetic_node_id(16);
    let method_unsafe_id = synthetic_node_id(17);
    let method_channel_id = synthetic_node_id(18);
    let method_unwrap_id = synthetic_node_id(19);
    let unsafe_start = source.find("pub fn has_unsafe").expect("unsafe start") as u32;
    let channel_start = source.find("pub fn unbounded").expect("channel start") as u32;
    let unwrap_start = source.find("pub fn has_unwrap").expect("unwrap start") as u32;
    let thing_start = source.find("pub struct Thing").expect("thing start") as u32;
    let method_unsafe_start = source
        .find("pub fn method_unsafe")
        .expect("method unsafe start") as u32;
    let method_channel_start = source
        .find("pub fn method_unbounded")
        .expect("method channel start") as u32;
    let method_unwrap_start = source
        .find("pub fn method_unwrap")
        .expect("method unwrap start") as u32;
    let unsafe_end = channel_start.saturating_sub(2);
    let channel_end = unwrap_start.saturating_sub(2);
    let unwrap_end = thing_start.saturating_sub(2);
    let thing_end = thing_start + "pub struct Thing;".len() as u32;
    let method_unsafe_end = method_channel_start.saturating_sub(6);
    let method_channel_end = method_unwrap_start.saturating_sub(6);
    let method_unwrap_end = source.len() as u32;

    let mut nodes = BTreeMap::new();
    for node in [
        Node {
            id: workspace_id,
            kind: NodeKind::Workspace,
            display_name: "syntax-fixture-workspace".to_string(),
            qualified_name: "syntax-fixture-workspace".to_string(),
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
            display_name: "syntax_fixture".to_string(),
            qualified_name: "syntax_fixture".to_string(),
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
            display_name: "syntax_fixture".to_string(),
            qualified_name: "syntax_fixture".to_string(),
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
            id: unsafe_id,
            kind: NodeKind::Item,
            display_name: "has_unsafe".to_string(),
            qualified_name: "syntax_fixture::has_unsafe".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((unsafe_start, unsafe_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: channel_id,
            kind: NodeKind::Item,
            display_name: "unbounded".to_string(),
            qualified_name: "syntax_fixture::unbounded".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((channel_start, channel_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: unwrap_id,
            kind: NodeKind::Item,
            display_name: "has_unwrap".to_string(),
            qualified_name: "syntax_fixture::has_unwrap".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Function),
            file: Some("src/lib.rs".to_string()),
            span: Some((unwrap_start, unwrap_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: thing_id,
            kind: NodeKind::Item,
            display_name: "Thing".to_string(),
            qualified_name: "syntax_fixture::Thing".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(module_id),
            item_kind: Some(ItemKind::Struct),
            file: Some("src/lib.rs".to_string()),
            span: Some((thing_start, thing_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: method_unsafe_id,
            kind: NodeKind::Item,
            display_name: "method_unsafe".to_string(),
            qualified_name: "syntax_fixture::Thing::method_unsafe".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(thing_id),
            item_kind: Some(ItemKind::Method),
            file: Some("src/lib.rs".to_string()),
            span: Some((method_unsafe_start, method_unsafe_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: method_channel_id,
            kind: NodeKind::Item,
            display_name: "method_unbounded".to_string(),
            qualified_name: "syntax_fixture::Thing::method_unbounded".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(thing_id),
            item_kind: Some(ItemKind::Method),
            file: Some("src/lib.rs".to_string()),
            span: Some((method_channel_start, method_channel_end)),
            module_source_file: None,
            module_child_dir: None,
            visibility: Some("pub".to_string()),
            attributes: Vec::new(),
            crate_target_kind: None,
        },
        Node {
            id: method_unwrap_id,
            kind: NodeKind::Item,
            display_name: "method_unwrap".to_string(),
            qualified_name: "syntax_fixture::Thing::method_unwrap".to_string(),
            crate_id: Some(crate_id),
            parent_id: Some(thing_id),
            item_kind: Some(ItemKind::Method),
            file: Some("src/lib.rs".to_string()),
            span: Some((method_unwrap_start, method_unwrap_end)),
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
            (module_id, unsafe_id),
            (module_id, channel_id),
            (module_id, unwrap_id),
            (module_id, thing_id),
            (thing_id, method_unsafe_id),
            (thing_id, method_channel_id),
            (thing_id, method_unwrap_id),
        ],
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let fingerprint = compute_fingerprint(&graph_store.workspace()).expect("compute fingerprint");
    persist_complete_synthetic_model(&graph_store, &fingerprint, &model)
        .expect("persist synthetic syntax structural snapshot");

    SnapshotCleanup { graph_store }
}

pub fn persist_native_syntax_structural_snapshot(workspace_root: &Path) -> SnapshotCleanup {
    let cleanup = persist_synthetic_syntax_structural_snapshot(workspace_root);
    rmc_graph_build::build_and_persist(
        &cleanup.graph_store.workspace(),
        &cleanup.graph_store,
        rmc_graph_build::BuildOptions {
            force_rebuild: true,
            ..rmc_graph_build::BuildOptions::legacy_cargo()
        },
    )
    .expect("build native syntax structural snapshot");
    cleanup
}
