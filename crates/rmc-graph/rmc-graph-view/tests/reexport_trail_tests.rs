use super::*;
use std::collections::BTreeMap;

use crate::{NavStep, NavigationTarget, Navigator, TrailKind};
use rmc_graph_model::{
    Binding, BindingKind, BindingVisibility, ExtractionModel, ItemKind, Namespace, Node, NodeId,
    NodeKind, workspace_hash,
};
use rmc_graph_store::{
    compute_fingerprint, open_current, persist_complete_synthetic_model, test_graph_store,
};

fn id(index: u8) -> NodeId {
    NodeId::from_raw_bytes([index; 32])
}

fn node(
    id: NodeId,
    kind: NodeKind,
    qualified_name: &str,
    crate_id: Option<NodeId>,
    parent_id: Option<NodeId>,
    file: Option<&str>,
    module_source_file: Option<&str>,
) -> Node {
    Node {
        id,
        kind,
        display_name: qualified_name
            .rsplit("::")
            .next()
            .unwrap_or(qualified_name)
            .to_string(),
        qualified_name: qualified_name.to_string(),
        crate_id,
        parent_id,
        item_kind: (kind == NodeKind::Item).then_some(ItemKind::Struct),
        file: file.map(str::to_string),
        span: file.map(|_| (0, 1)),
        module_source_file: module_source_file.map(str::to_string),
        // A module layout has both parts; the child directory is not read here.
        module_child_dir: module_source_file
            .map(|file| file.rsplit_once('/').map_or("", |(dir, _)| dir).to_string()),
        visibility: Some("pub".to_string()),
        attributes: Vec::new(),
        crate_target_kind: (kind == NodeKind::Crate).then(|| "lib".to_string()),
    }
}

fn reexport(from_module: NodeId, visible_name: &str, target: NodeId) -> Binding {
    Binding {
        from_module,
        namespace: Namespace::Type,
        visible_name: visible_name.to_string(),
        target,
        kind: BindingKind::NamedImport,
        visibility: BindingVisibility::Public,
        is_explicit_pub_use: true,
    }
}

const DEF_LIB: &str = "pub mod id;\npub use id::SessionId;\n";
const DEF_ID: &str = "pub struct SessionId;\n";
const PROTO_LIB: &str = "#[cfg(test)]\nmod tests {}\n\npub use def::{\n    Other,\n    SessionId,\n};\n\npub mod wire {\n    pub use crate::SessionId;\n}\n";
const OUTER_LIB: &str = "pub use proto::SessionId as Sid;\n";

struct TrailFixture {
    _data_dir: tempfile::TempDir,
    workspace_root: tempfile::TempDir,
    snap: rmc_graph_store::OpenedSnapshot,
}

/// Three crates: `def` defines `def::id::SessionId` and re-exports it from its root; `proto`
/// re-exports it from `def` (two compilations: the lib and its cfg(test) copy) and again from its
/// inline module `wire`; `outer` re-exports `proto::SessionId as Sid`. The graph binds every
/// re-export to the item itself.
fn trail_fixture() -> TrailFixture {
    let workspace_root = tempfile::tempdir().expect("workspace tempdir");
    let root = workspace_root.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"def\", \"proto\", \"outer\"]\n",
    )
    .expect("write Cargo.toml");
    for (path, text) in [
        (
            "def/Cargo.toml",
            "[package]\nname = \"def\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "proto/Cargo.toml",
            "[package]\nname = \"proto\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "outer/Cargo.toml",
            "[package]\nname = \"outer\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        ("def/src/lib.rs", DEF_LIB),
        ("def/src/id.rs", DEF_ID),
        ("proto/src/lib.rs", PROTO_LIB),
        ("outer/src/lib.rs", OUTER_LIB),
    ] {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("create src");
        std::fs::write(path, text).expect("write source");
    }

    let workspace = id(1);
    let (def_crate, proto_crate, proto_test_crate, outer_crate) = (id(2), id(3), id(4), id(5));
    let (def_root, def_id, proto_root, proto_test_root, proto_wire, outer_root) =
        (id(10), id(11), id(12), id(13), id(14), id(15));
    let session_id = id(20);
    let nodes = [
        node(workspace, NodeKind::Workspace, "ws", None, None, None, None),
        node(
            def_crate,
            NodeKind::Crate,
            "def",
            Some(def_crate),
            Some(workspace),
            None,
            None,
        ),
        node(
            proto_crate,
            NodeKind::Crate,
            "proto",
            Some(proto_crate),
            Some(workspace),
            None,
            None,
        ),
        node(
            proto_test_crate,
            NodeKind::Crate,
            "proto",
            Some(proto_test_crate),
            Some(workspace),
            None,
            None,
        ),
        node(
            outer_crate,
            NodeKind::Crate,
            "outer",
            Some(outer_crate),
            Some(workspace),
            None,
            None,
        ),
        node(
            def_root,
            NodeKind::Module,
            "def",
            Some(def_crate),
            Some(def_crate),
            Some("def/src/lib.rs"),
            Some("def/src/lib.rs"),
        ),
        node(
            def_id,
            NodeKind::Module,
            "def::id",
            Some(def_crate),
            Some(def_root),
            Some("def/src/lib.rs"),
            Some("def/src/id.rs"),
        ),
        node(
            proto_root,
            NodeKind::Module,
            "proto",
            Some(proto_crate),
            Some(proto_crate),
            Some("proto/src/lib.rs"),
            Some("proto/src/lib.rs"),
        ),
        node(
            proto_test_root,
            NodeKind::Module,
            "proto",
            Some(proto_test_crate),
            Some(proto_test_crate),
            Some("proto/src/lib.rs"),
            Some("proto/src/lib.rs"),
        ),
        node(
            proto_wire,
            NodeKind::Module,
            "proto::wire",
            Some(proto_crate),
            Some(proto_root),
            Some("proto/src/lib.rs"),
            Some("proto/src/lib.rs"),
        ),
        node(
            outer_root,
            NodeKind::Module,
            "outer",
            Some(outer_crate),
            Some(outer_crate),
            Some("outer/src/lib.rs"),
            Some("outer/src/lib.rs"),
        ),
        node(
            session_id,
            NodeKind::Item,
            "def::id::SessionId",
            Some(def_crate),
            Some(def_id),
            Some("def/src/id.rs"),
            None,
        ),
    ];
    let model = ExtractionModel {
        workspace_root: root.to_path_buf(),
        workspace_hash: workspace_hash(root),
        workspace_id: workspace,
        nodes: nodes
            .into_iter()
            .map(|node| (node.id, node))
            .collect::<BTreeMap<_, _>>(),
        bindings: vec![
            reexport(def_root, "SessionId", session_id),
            reexport(proto_root, "SessionId", session_id),
            reexport(proto_test_root, "SessionId", session_id),
            reexport(proto_wire, "SessionId", session_id),
            reexport(outer_root, "Sid", session_id),
        ],
        usages: Vec::new(),
        contains: vec![
            (workspace, def_crate),
            (workspace, proto_crate),
            (workspace, proto_test_crate),
            (workspace, outer_crate),
            (def_crate, def_root),
            (def_root, def_id),
            (def_id, session_id),
            (proto_crate, proto_root),
            (proto_root, proto_wire),
            (proto_test_crate, proto_test_root),
            (outer_crate, outer_root),
        ],
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let data_dir = tempfile::tempdir().expect("data tempdir");
    let store = test_graph_store(data_dir.path(), root).unwrap();
    let fingerprint = compute_fingerprint(&store.workspace()).expect("compute fingerprint");
    persist_complete_synthetic_model(&store, &fingerprint, &model).expect("persist model");
    let snap = open_current(&store)
        .expect("open current")
        .expect("current snapshot");
    TrailFixture {
        _data_dir: data_dir,
        workspace_root,
        snap,
    }
}

fn trail_of(fixture: &TrailFixture) -> Vec<NeighborSlot> {
    Navigator::new(&fixture.snap)
        .with_budget(20_000)
        .follow_trail(
            NavigationTarget::QualifiedName("def::id::SessionId".to_string()),
            &[NavStep::FollowTrail(TrailKind::ReExportChain)],
        )
        .expect("re-export trail")
        .trail()
        .to_vec()
}

fn line_of(text: &str, needle: &str) -> u32 {
    text.lines()
        .position(|line| line.contains(needle))
        .map(|index| index as u32 + 1)
        .expect("needle line")
}

#[test]
fn a_re_export_trail_gives_each_step_once_in_from_to_order_with_its_site() {
    let fixture = trail_fixture();
    let trail = trail_of(&fixture);
    let labels = trail.iter().map(NeighborSlot::label).collect::<Vec<_>>();
    // The cfg(test) copy of `proto` gives no second `proto::SessionId`, and `outer` (which goes
    // through `proto`) comes after `proto`, not in name order.
    assert_eq!(
        labels,
        [
            "def::SessionId",
            "proto::SessionId",
            "proto::wire::SessionId",
            "outer::Sid"
        ]
    );
    let sites = trail
        .iter()
        .map(|slot| {
            let site = slot.site().expect("site");
            (
                site.file().to_string(),
                site.line(),
                site.use_path().to_string(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        sites,
        [
            (
                "def/src/lib.rs".to_string(),
                line_of(DEF_LIB, "pub use"),
                "id::SessionId".to_string()
            ),
            (
                "proto/src/lib.rs".to_string(),
                line_of(PROTO_LIB, "    SessionId,"),
                "def::SessionId".to_string()
            ),
            (
                "proto/src/lib.rs".to_string(),
                line_of(PROTO_LIB, "pub use crate::SessionId"),
                "crate::SessionId".to_string()
            ),
            (
                "outer/src/lib.rs".to_string(),
                1,
                "proto::SessionId as Sid".to_string()
            ),
        ]
    );
}

#[test]
fn a_stale_snapshot_gives_the_merged_steps_in_graph_order_with_no_site() {
    let fixture = trail_fixture();
    std::fs::write(
        fixture.workspace_root.path().join("outer/src/lib.rs"),
        "pub use proto::SessionId as Sid;\npub fn changed() {}\n",
    )
    .expect("change a source");
    let trail = trail_of(&fixture);
    let labels = trail.iter().map(NeighborSlot::label).collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            "def::SessionId",
            "outer::Sid",
            "proto::SessionId",
            "proto::wire::SessionId"
        ]
    );
    assert!(trail.iter().all(|slot| slot.site().is_none()));
}

#[test]
fn use_leaves_read_pub_uses_with_their_paths_lines_and_inline_modules() {
    let text = "use private::Hidden;\npub(self) use own::NotReexported;\npub(crate) use a::b::{self, C as D, e::*};\nmod m {\n    pub use super::X;\n}\n";
    let leaves = use_leaves(text)
        .into_iter()
        .map(|leaf| {
            let use_path = leaf.use_path();
            (leaf.inline_path, use_path, leaf.visible, leaf.line)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        leaves,
        [
            (Vec::new(), "a::b".to_string(), "b".to_string(), 3),
            (Vec::new(), "a::b::C as D".to_string(), "D".to_string(), 3),
            (Vec::new(), "a::b::e::*".to_string(), "*".to_string(), 3),
            (
                vec!["m".to_string()],
                "super::X".to_string(),
                "X".to_string(),
                5
            ),
        ]
    );
    assert!(use_leaves("pub use broken::{").is_empty());
}

#[test]
fn a_use_prefix_names_its_source_modules() {
    let module = ["app".to_string(), "net".to_string()];
    let path = |segments: &[&str]| segments.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        source_modules(&module, &path(&["crate", "id"]), Some("app")),
        ["app::id"]
    );
    assert_eq!(
        source_modules(&module, &path(&["self", "x"]), Some("app")),
        ["app::net::x"]
    );
    assert_eq!(
        source_modules(&module, &path(&["super"]), Some("app")),
        ["app"]
    );
    assert!(source_modules(&module, &path(&["super", "super", "super"]), Some("app")).is_empty());
    // A plain first segment: a child module, an extern crate, or a crate-root path.
    assert_eq!(
        source_modules(&module, &path(&["domain"]), Some("app")),
        ["app::net::domain", "domain", "app::domain"]
    );
    assert_eq!(source_modules(&module, &[], Some("app")), ["app::net"]);
}

fn path_of(fixture: &TrailFixture, path: &str) -> Vec<String> {
    let target = rmc_graph_query::resolve::resolve_qualified_name_with_node(
        &fixture.snap,
        "def::id::SessionId",
    )
    .expect("resolve")
    .expect("definition")
    .0;
    re_export_path(&fixture.snap, target, path)
        .expect("re-export path")
        .into_iter()
        .map(|hop| hop.path)
        .collect()
}

#[test]
fn a_re_export_path_follows_the_use_paths_back_to_the_definition() {
    let fixture = trail_fixture();
    // `outer::Sid` goes through `proto::SessionId`, not through `proto::wire`.
    assert_eq!(
        path_of(&fixture, "outer::Sid"),
        ["def::SessionId", "proto::SessionId", "outer::Sid"]
    );
    // `wire` re-exports `crate::SessionId`, the root of `proto`.
    assert_eq!(
        path_of(&fixture, "proto::wire::SessionId"),
        [
            "def::SessionId",
            "proto::SessionId",
            "proto::wire::SessionId"
        ]
    );
    assert_eq!(path_of(&fixture, "def::SessionId"), ["def::SessionId"]);
    // The definition itself and a name that no step makes have no path.
    assert!(path_of(&fixture, "def::id::SessionId").is_empty());
    assert!(path_of(&fixture, "outer::Missing").is_empty());
}

#[test]
fn a_re_export_hop_carries_its_pub_use_site() {
    let fixture = trail_fixture();
    let target = rmc_graph_query::resolve::resolve_qualified_name_with_node(
        &fixture.snap,
        "def::id::SessionId",
    )
    .expect("resolve")
    .expect("definition")
    .0;
    let hops = re_export_path(&fixture.snap, target, "outer::Sid").expect("re-export path");
    let last = hops.last().expect("a hop");
    assert_eq!(last.file.as_deref(), Some("outer/src/lib.rs"));
    assert_eq!(last.line, Some(1));
    assert_eq!(last.use_path.as_deref(), Some("proto::SessionId as Sid"));
}

#[test]
fn deep_use_trees_and_inline_modules_preserve_reexport_provenance() {
    // Nested `pub use` tree deeper than 64 segments and nested inline modules deeper than 64
    // levels both preserve their leaves in exact order. Run `use_leaves` with `PARSE_STACK_BYTES`
    // (as `read_use_leaves` does for `syn::parse_file` in debug builds).
    let deep_segments = (0..70)
        .map(|i| format!("m{i}"))
        .collect::<Vec<_>>()
        .join("::");
    let deep_use = format!("pub use crate::{deep_segments}::Relay as DeepRelay;\n");
    let mut deep_mod = String::new();
    for i in 0..70 {
        deep_mod.push_str(&format!("pub mod n{i} {{\n"));
    }
    deep_mod.push_str("pub use super::Relay as InnerRelay;\n");
    for _ in 0..70 {
        deep_mod.push_str("}\n");
    }
    let (leaves, mod_leaves) = std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(PARSE_STACK_BYTES)
            .spawn_scoped(scope, || (use_leaves(&deep_use), use_leaves(&deep_mod)))
            .expect("spawn parse thread")
            .join()
            .expect("join parse thread")
    });
    assert_eq!(leaves.len(), 1);
    assert_eq!(leaves[0].visible, "DeepRelay");
    assert_eq!(leaves[0].original, "Relay");
    assert_eq!(leaves[0].prefix.len(), 71);
    assert_eq!(leaves[0].line, 1);
    assert_eq!(mod_leaves.len(), 1);
    assert_eq!(mod_leaves[0].inline_path.len(), 70);
    assert_eq!(mod_leaves[0].visible, "InnerRelay");
    assert_eq!(mod_leaves[0].original, "Relay");
    assert_eq!(mod_leaves[0].line, 71);

    // End-to-end `re_export_path`: `DeepRelay` re-exports `Relay` through a 70-segment `pub use`
    // path and must keep both the preceding `Relay` hop and its own `file`/`line`/`use_path`.
    let workspace_root = tempfile::tempdir().expect("workspace tempdir");
    let root = workspace_root.path();
    std::fs::create_dir_all(root.join("src")).expect("create src");
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"deep-reexport\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .expect("write Cargo.toml");

    let mut lib_src = String::from("pub mod leaf {\n    pub struct Item;\n}\n");
    for i in 0..70 {
        lib_src.push_str(&format!("pub mod m{i} {{\n"));
    }
    lib_src.push_str("pub use crate::leaf::Item as Relay;\n");
    for _ in 0..70 {
        lib_src.push_str("}\n");
    }
    let deep_relay_line = lib_src.lines().count() as u32 + 1;
    lib_src.push_str(&deep_use);
    std::fs::write(root.join("src/lib.rs"), &lib_src).expect("write src/lib.rs");

    let ws_id = id(1);
    let crate_id = id(2);
    let root_mod = id(3);
    let leaf_mod = id(4);
    let item_id = id(5);
    let mut nodes_vec = vec![
        node(ws_id, NodeKind::Workspace, "ws", None, None, None, None),
        node(
            crate_id,
            NodeKind::Crate,
            "deep_reexport",
            Some(crate_id),
            Some(ws_id),
            None,
            None,
        ),
        node(
            root_mod,
            NodeKind::Module,
            "deep_reexport",
            Some(crate_id),
            Some(crate_id),
            Some("src/lib.rs"),
            Some("src/lib.rs"),
        ),
        node(
            leaf_mod,
            NodeKind::Module,
            "deep_reexport::leaf",
            Some(crate_id),
            Some(root_mod),
            Some("src/lib.rs"),
            Some("src/lib.rs"),
        ),
        node(
            item_id,
            NodeKind::Item,
            "deep_reexport::leaf::Item",
            Some(crate_id),
            Some(leaf_mod),
            Some("src/lib.rs"),
            None,
        ),
    ];
    let mut contains = vec![
        (ws_id, crate_id),
        (crate_id, root_mod),
        (root_mod, leaf_mod),
        (leaf_mod, item_id),
    ];
    let mut parent = root_mod;
    let mut qname = "deep_reexport".to_string();
    for i in 0..70u8 {
        let mod_id = id(10 + i);
        qname.push_str(&format!("::m{i}"));
        nodes_vec.push(node(
            mod_id,
            NodeKind::Module,
            &qname,
            Some(crate_id),
            Some(parent),
            Some("src/lib.rs"),
            Some("src/lib.rs"),
        ));
        contains.push((parent, mod_id));
        parent = mod_id;
    }
    let relay_mod = parent;
    let relay_path = format!("{qname}::Relay");

    let model = ExtractionModel {
        workspace_root: root.to_path_buf(),
        workspace_hash: workspace_hash(root),
        workspace_id: ws_id,
        nodes: nodes_vec
            .into_iter()
            .map(|n| (n.id, n))
            .collect::<BTreeMap<_, _>>(),
        bindings: vec![
            reexport(relay_mod, "Relay", item_id),
            reexport(root_mod, "DeepRelay", item_id),
        ],
        usages: Vec::new(),
        contains,
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };
    let data_dir = tempfile::tempdir().expect("data tempdir");
    let store = test_graph_store(data_dir.path(), root).expect("graph store");
    let fingerprint = compute_fingerprint(&store.workspace()).expect("fingerprint");
    persist_complete_synthetic_model(&store, &fingerprint, &model).expect("persist");
    let snap = open_current(&store).expect("open").expect("snapshot");

    let hops = re_export_path(&snap, item_id, "deep_reexport::DeepRelay").expect("re-export path");
    assert_eq!(hops.len(), 2, "{hops:#?}");
    assert_eq!(hops[0].path, relay_path);
    assert_eq!(hops[0].file.as_deref(), Some("src/lib.rs"));
    assert_eq!(hops[0].line, Some(74));
    assert_eq!(hops[1].path, "deep_reexport::DeepRelay");
    assert_eq!(hops[1].file.as_deref(), Some("src/lib.rs"));
    assert_eq!(hops[1].line, Some(deep_relay_line));
    assert_eq!(
        hops[1].use_path.as_deref(),
        Some(format!("crate::{deep_segments}::Relay as DeepRelay").as_str())
    );
}
