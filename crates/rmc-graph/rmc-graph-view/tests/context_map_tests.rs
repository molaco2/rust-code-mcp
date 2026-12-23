use super::super::{ItemKind, Node, NodeId, NodeKind};
use std::collections::{BTreeMap, HashMap};

use crate::test_support::id;
use crate::{Location, Navigator};
use rmc_graph_model::{
    Binding, BindingKind, BindingVisibility, ExtractionModel, Namespace, ReferenceKind, Usage,
    UsageCategory, workspace_hash,
};
use rmc_graph_store::{
    OpenedSnapshot, compute_fingerprint, open_current, persist_complete_synthetic_model,
    test_graph_store,
};

fn base_node(id: NodeId, kind: NodeKind, name: &str, qname: &str) -> Node {
    Node {
        id,
        kind,
        display_name: name.into(),
        qualified_name: qname.into(),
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

struct MapFixture {
    ws_id: NodeId,
    nodes: BTreeMap<NodeId, Node>,
    bindings: Vec<Binding>,
    usages: Vec<Usage>,
    contains: Vec<(NodeId, NodeId)>,
}

impl MapFixture {
    fn new(ws_id: NodeId) -> Self {
        let nodes = BTreeMap::from([(ws_id, base_node(ws_id, NodeKind::Workspace, "ws", "ws"))]);
        Self {
            ws_id,
            nodes,
            bindings: Vec::new(),
            usages: Vec::new(),
            contains: Vec::new(),
        }
    }

    fn add_crate(
        &mut self,
        base: u8,
        name: &str,
        kind: Option<&str>,
        file: &str,
    ) -> (NodeId, NodeId, NodeId) {
        let (cid, mid, fid) = (id(base), id(base + 1), id(base + 2));
        self.nodes.insert(
            cid,
            Node {
                crate_id: Some(cid),
                parent_id: Some(self.ws_id),
                crate_target_kind: kind.map(str::to_owned),
                ..base_node(cid, NodeKind::Crate, name, name)
            },
        );
        self.nodes.insert(
            mid,
            Node {
                crate_id: Some(cid),
                parent_id: Some(cid),
                file: Some(file.into()),
                span: Some((0, 64)),
                module_source_file: Some(file.into()),
                module_child_dir: file.rsplit_once('/').map(|(dir, _)| dir.to_owned()),
                visibility: Some("pub".into()),
                ..base_node(mid, NodeKind::Module, name, name)
            },
        );
        let qname = format!("{name}::entry");
        self.nodes.insert(
            fid,
            Node {
                crate_id: Some(cid),
                parent_id: Some(mid),
                item_kind: Some(ItemKind::Function),
                file: Some(file.into()),
                span: Some((0, 32)),
                visibility: Some("pub".into()),
                ..base_node(fid, NodeKind::Item, "entry", &qname)
            },
        );
        self.contains
            .extend([(self.ws_id, cid), (cid, mid), (mid, fid)]);
        (cid, mid, fid)
    }

    fn add_call(
        &mut self,
        target: NodeId,
        from: (NodeId, NodeId),
        file: &str,
        category: UsageCategory,
    ) {
        self.usages.push(Usage {
            target,
            consumer_module: from.0,
            file: file.into(),
            start: 8,
            end: 16,
            category,
            reference_kind: ReferenceKind::DirectCall,
            consumer_function: Some(from.1),
        });
    }

    fn add_extern_prelude(
        &mut self,
        consumer_crate: NodeId,
        consumer_mod: NodeId,
        producer_mod: NodeId,
        name: &str,
    ) {
        self.bindings.push(Binding {
            from_module: consumer_mod,
            namespace: Namespace::Type,
            visible_name: name.into(),
            target: producer_mod,
            kind: BindingKind::ExternCrateImport,
            visibility: BindingVisibility::Crate(consumer_crate),
            is_explicit_pub_use: false,
        });
    }

    fn persist(self, ws: &std::path::Path) -> (tempfile::TempDir, OpenedSnapshot) {
        let data = tempfile::tempdir().expect("data");
        let snap = self.persist_in(ws, data.path());
        (data, snap)
    }

    fn persist_in(self, ws: &std::path::Path, data: &std::path::Path) -> OpenedSnapshot {
        let model = ExtractionModel {
            workspace_root: ws.to_path_buf(),
            workspace_hash: workspace_hash(ws),
            workspace_id: self.ws_id,
            nodes: self.nodes,
            bindings: self.bindings,
            usages: self.usages,
            contains: self.contains,
            signatures: Vec::new(),
            statics: Vec::new(),
            trait_implementation_sets: Vec::new(),
            semantic_facts: Default::default(),
        };
        let store = test_graph_store(data, ws).unwrap();
        let fp = compute_fingerprint(&store.workspace()).expect("fingerprint");
        persist_complete_synthetic_model(&store, &fp, &model).expect("persist");
        open_current(&store).expect("open").expect("current")
    }
}

/// M-072: map-pane Ce/Ca for a crate equals `crate_dependency_metric` for the
/// same crate_id — including when a second compilation node reuses the name.
#[test]
fn map_pane_afferent_efferent_match_crate_metrics() {
    use rmc_graph_query::prelude::*;

    let workspace_root = tempfile::tempdir().expect("workspace");
    std::fs::write(
        workspace_root.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"producer\", \"consumer\"]\n",
    )
    .expect("workspace Cargo.toml");
    for pkg in ["producer", "consumer"] {
        let dir = workspace_root.path().join(pkg);
        std::fs::create_dir_all(dir.join("src")).expect("pkg src");
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{pkg}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .expect("pkg Cargo.toml");
        std::fs::write(dir.join("src/lib.rs"), " ".repeat(64)).expect("pkg lib");
    }

    let mut fx = MapFixture::new(id(0x10));
    let (producer_crate, _, producer_item) =
        fx.add_crate(0x20, "producer", Some("lib"), "producer/src/lib.rs");
    let (consumer_lib, consumer_mod, consumer_item) =
        fx.add_crate(0x30, "consumer", Some("lib"), "consumer/src/lib.rs");
    let consumer_test = id(0x3f);
    fx.nodes.insert(
        consumer_test,
        Node {
            crate_id: Some(consumer_test),
            parent_id: Some(fx.ws_id),
            crate_target_kind: Some("test".into()),
            ..base_node(consumer_test, NodeKind::Crate, "consumer", "consumer")
        },
    );
    fx.contains.push((fx.ws_id, consumer_test));
    fx.add_call(
        producer_item,
        (consumer_mod, consumer_item),
        "consumer/src/lib.rs",
        UsageCategory::Read,
    );
    let (_data_dir, snap) = fx.persist(workspace_root.path());

    let metrics = snap
        .crate_dependency_metric()
        .expect("crate_dependency_metric");
    let by_id: HashMap<NodeId, _> = metrics.iter().map(|m| (m.crate_id, m)).collect();
    let lib = by_id.get(&consumer_lib).expect("consumer lib metric");
    let test = by_id.get(&consumer_test).expect("consumer test metric");
    assert_eq!(lib.efferent, 1, "consumer depends on producer");
    assert_eq!(lib.afferent, 0);
    assert_eq!(
        (lib.afferent, lib.efferent),
        (test.afferent, test.efferent),
        "same projected name must share Ce/Ca across compilation nodes"
    );
    let producer = by_id.get(&producer_crate).expect("producer metric");
    assert_eq!(producer.afferent, 1);
    assert_eq!(producer.efferent, 0);

    let view = Navigator::new(&snap)
        .with_budget(20_000)
        .goto(Location::Crate(consumer_lib))
        .expect("goto consumer lib");
    let pins = view.map_pane().crates();
    assert!(
        !pins.is_empty(),
        "map-pane should pin at least the focused crate"
    );
    for pin in pins {
        let metric = by_id
            .get(&pin.id())
            .unwrap_or_else(|| panic!("metric missing for map pin {}", pin.name()));
        assert_eq!(
            (pin.afferent(), pin.efferent()),
            (metric.afferent, metric.efferent),
            "map-pane vs crate_metrics for {}",
            pin.name()
        );
    }
}

#[test]
fn issue_12_map_pane_role_filters_metrics_and_omits_spurious_unknown() {
    use crate::{ViewOptions, map_pane_scope_key};

    let build_snap = |extra_unknown: bool| {
        let ws = tempfile::tempdir().expect("ws");
        std::fs::write(ws.path().join("Cargo.toml"), "[workspace]\nmembers=[]\n").unwrap();
        let mut fx = MapFixture::new(id(0x01));
        let (prod_c, _, prod_fn) =
            fx.add_crate(0x10, "producer", Some("lib"), "producer/src/lib.rs");
        let (_, cons_m, cons_fn) =
            fx.add_crate(0x20, "consumer", Some("lib"), "consumer/src/lib.rs");
        let (_, it_m, it_fn) =
            fx.add_crate(0x30, "it_suite", Some("test"), "producer/tests/it_suite.rs");
        fx.add_call(
            prod_fn,
            (cons_m, cons_fn),
            "consumer/src/lib.rs",
            UsageCategory::Read,
        );
        fx.add_call(
            prod_fn,
            (it_m, it_fn),
            "producer/tests/it_suite.rs",
            UsageCategory::Test,
        );
        if extra_unknown {
            let (_, unk_m, unk_fn) = fx.add_crate(0x40, "legacy", None, "legacy/src/lib.rs");
            fx.add_call(
                prod_fn,
                (unk_m, unk_fn),
                "legacy/src/lib.rs",
                UsageCategory::Read,
            );
        }
        let (data, snap) = fx.persist(ws.path());
        (ws, data, snap, prod_c)
    };

    let (_ws, _data, snap, prod_c) = build_snap(false);
    let prod_opts = ViewOptions::default();
    let prod_view = Navigator::new(&snap)
        .with_view_options(prod_opts.clone())
        .with_budget(20_000)
        .goto(Location::Crate(prod_c))
        .expect("goto producer");
    let prod_pin = prod_view
        .map_pane()
        .crates()
        .iter()
        .find(|p| p.id() == prod_c)
        .unwrap();
    assert_eq!((prod_pin.afferent(), prod_pin.efferent()), (1, 0));
    assert_eq!(prod_view.map_pane().target_kinds(), &["lib", "bin"]);

    let test_opts = ViewOptions::default().with_roles(true, false);
    let test_view = Navigator::new(&snap)
        .with_view_options(test_opts.clone())
        .with_budget(20_000)
        .goto(Location::Crate(prod_c))
        .expect("goto producer with tests");
    let test_pin = test_view
        .map_pane()
        .crates()
        .iter()
        .find(|p| p.id() == prod_c)
        .unwrap();
    assert_eq!((test_pin.afferent(), test_pin.efferent()), (2, 0));
    assert_ne!(
        map_pane_scope_key(prod_view.map_pane(), &prod_opts),
        map_pane_scope_key(test_view.map_pane(), &test_opts)
    );

    let (_ws2, _data2, unk_snap, unk_prod) = build_snap(true);
    let unk_view = Navigator::new(&unk_snap)
        .with_budget(20_000)
        .goto(Location::Crate(unk_prod))
        .expect("goto producer with unknown neighbor");
    assert_eq!(
        unk_view.map_pane().target_kinds(),
        &["lib", "bin", "unknown"]
    );
}

#[test]
fn map_pane_counts_manifest_prelude_and_excludes_dev_prelude_under_production() {
    use crate::ViewOptions;

    let ws = tempfile::tempdir().expect("ws");
    std::fs::write(ws.path().join("Cargo.toml"), "[workspace]\nmembers=[]\n").unwrap();
    let mut fx = MapFixture::new(id(0x02));
    let (cons_lib, cons_mod, _) =
        fx.add_crate(0x10, "consumer", Some("lib"), "consumer/src/lib.rs");
    let (cons_test, cons_test_mod, _) =
        fx.add_crate(0x20, "consumer", Some("test"), "consumer/src/lib.rs");
    let (unused_c, unused_mod, _) =
        fx.add_crate(0x30, "unused_dep", Some("lib"), "unused_dep/src/lib.rs");
    let (_, dev_mod, _) = fx.add_crate(0x40, "dev_dep", Some("lib"), "dev_dep/src/lib.rs");
    fx.add_extern_prelude(cons_lib, cons_mod, unused_mod, "unused_dep");
    fx.add_extern_prelude(cons_test, cons_test_mod, unused_mod, "unused_dep");
    fx.add_extern_prelude(cons_test, cons_test_mod, dev_mod, "dev_dep");
    let (_data, snap) = fx.persist(ws.path());

    let pin_for = |include_tests: bool, target: NodeId| {
        let view = Navigator::new(&snap)
            .with_view_options(ViewOptions::default().with_roles(include_tests, false))
            .with_budget(20_000)
            .goto(Location::Crate(target))
            .expect("goto");
        let pin = view
            .map_pane()
            .crates()
            .iter()
            .find(|p| p.id() == target)
            .unwrap();
        (pin.afferent(), pin.efferent())
    };
    assert_eq!(pin_for(false, cons_lib), (0, 1));
    assert_eq!(pin_for(false, unused_c), (1, 0));
    assert_eq!(pin_for(true, cons_lib), (0, 2));
}

fn map_cache_test_tempdir(prefix: &str) -> tempfile::TempDir {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|dir| dir.join("Cargo.lock").is_file())
        .expect("workspace root")
        .join("target/test-data");
    std::fs::create_dir_all(&base).expect("create target/test-data");
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(&base)
        .expect("tempdir in target/test-data")
}

#[test]
fn role_crate_graph_cache_hits_exact_arc_isolates_filters_and_invalidates_on_rebuild() {
    use super::{ROLE_CRATE_GRAPH_CACHE_CAPACITY, RoleCrateGraph, build_map_pane};
    use crate::ViewOptions;
    use rmc_graph_roles::{RoleFilter, RoleMap};
    use std::sync::Arc;

    assert_eq!(ROLE_CRATE_GRAPH_CACHE_CAPACITY, 8);
    let root = map_cache_test_tempdir("map-pane-cache-");
    let (ws, data) = (root.path().join("ws"), root.path().join("data"));
    std::fs::create_dir_all(&ws).expect("ws dir");
    std::fs::create_dir_all(&data).expect("data dir");
    std::fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers=[]\n").expect("Cargo.toml");

    let build_model = |with_extra: bool| {
        let mut fx = MapFixture::new(id(0x03));
        let (prod_c, prod_m, prod_fn) =
            fx.add_crate(0x10, "producer", Some("lib"), "producer/src/lib.rs");
        let (_, cons_m, cons_fn) =
            fx.add_crate(0x20, "consumer", Some("lib"), "consumer/src/lib.rs");
        let (_, it_m, it_fn) =
            fx.add_crate(0x30, "it_suite", Some("test"), "producer/tests/it_suite.rs");
        fx.add_call(
            prod_fn,
            (cons_m, cons_fn),
            "consumer/src/lib.rs",
            UsageCategory::Read,
        );
        fx.add_call(
            prod_fn,
            (it_m, it_fn),
            "producer/tests/it_suite.rs",
            UsageCategory::Test,
        );
        fx.bindings.push(Binding {
            from_module: cons_m,
            namespace: Namespace::Value,
            visible_name: "entry".into(),
            target: prod_fn,
            kind: BindingKind::NamedImport,
            visibility: BindingVisibility::Private,
            is_explicit_pub_use: false,
        });
        if with_extra {
            let (_, extra_m, extra_fn) =
                fx.add_crate(0x40, "extra", Some("lib"), "extra/src/lib.rs");
            fx.add_call(
                prod_fn,
                (extra_m, extra_fn),
                "extra/src/lib.rs",
                UsageCategory::Read,
            );
        }
        (fx, prod_c, prod_m, cons_m)
    };

    let (fx1, prod_c, prod_m, cons_m) = build_model(false);
    let snap1 = fx1.persist_in(&ws, &data);
    let roles1 = RoleMap::for_snapshot(&snap1).expect("roles1");

    let g1 = RoleCrateGraph::for_snapshot(&snap1, &roles1, RoleFilter::PRODUCTION).expect("g1");
    let g2 = RoleCrateGraph::for_snapshot(&snap1, &roles1, RoleFilter::PRODUCTION).expect("g2");
    assert!(Arc::ptr_eq(&g1, &g2));
    assert_eq!(
        *g1,
        RoleCrateGraph::build(&snap1, &roles1, RoleFilter::PRODUCTION).expect("uncached")
    );

    let tests_filter = RoleFilter {
        include_tests: true,
        include_examples: false,
    };
    let g_tests = RoleCrateGraph::for_snapshot(&snap1, &roles1, tests_filter).expect("g_tests");
    assert!(!Arc::ptr_eq(&g1, &g_tests));
    assert_eq!(
        (g1.afferent.get(&prod_c), g_tests.afferent.get(&prod_c)),
        (Some(&1), Some(&2))
    );

    let opts = ViewOptions::default();
    let pane1 = build_map_pane(&snap1, &Location::Module(cons_m), &opts).expect("pane1");
    assert_eq!(
        pane1,
        build_map_pane(&snap1, &Location::Module(cons_m), &opts).expect("pane2")
    );
    assert!(pane1.modules().iter().any(|m| m.id() == prod_m));

    // Rebuild in the same workspace with an extra crate edge (new graph_id).
    let (fx2, prod_c2, _, _) = build_model(true);
    let snap2 = fx2.persist_in(&ws, &data);
    assert_ne!(snap1.graph_id(), snap2.graph_id());
    let roles2 = RoleMap::for_snapshot(&snap2).expect("roles2");
    let g_rebuilt =
        RoleCrateGraph::for_snapshot(&snap2, &roles2, RoleFilter::PRODUCTION).expect("g_rebuilt");
    assert!(!Arc::ptr_eq(&g1, &g_rebuilt));
    assert_eq!(g_rebuilt.afferent.get(&prod_c2), Some(&2));

    let pane_rebuilt =
        build_map_pane(&snap2, &Location::Crate(prod_c2), &opts).expect("pane_rebuilt");
    let prod_pin = pane_rebuilt
        .crates()
        .iter()
        .find(|pin| pin.id() == prod_c2)
        .expect("producer pin");
    assert_eq!((prod_pin.afferent(), prod_pin.efferent()), (2, 0));
}

#[test]
fn role_crate_graph_cache_evicts_lru_at_cap_8_and_distinguishes_keys() {
    use super::{
        ROLE_CRATE_GRAPH_CACHE_CAPACITY, RoleCrateGraph, RoleCrateGraphCache, RoleCrateGraphKey,
    };
    use rmc_graph_roles::RoleFilter;
    use std::sync::Arc;

    let open_id = |dir: &std::path::Path| {
        rmc_workspace_fs::WorkspaceRoot::open(dir)
            .expect("root")
            .handle()
            .identity()
    };
    let dir_a = map_cache_test_tempdir("map-lru-a-");
    let dir_b = map_cache_test_tempdir("map-lru-b-");
    let (id_a, id_b) = (open_id(dir_a.path()), open_id(dir_b.path()));

    let key =
        |ws_id, root: &std::path::Path, graph_id: &str, filter: RoleFilter| RoleCrateGraphKey {
            workspace_identity: ws_id,
            workspace_root: root.to_path_buf(),
            graph_id: graph_id.to_owned(),
            semantic_model_digest: format!("digest-{graph_id}"),
            fingerprint: format!("fp-{graph_id}"),
            filter,
        };

    let cache = RoleCrateGraphCache::new(ROLE_CRATE_GRAPH_CACHE_CAPACITY);
    let keys: Vec<RoleCrateGraphKey> = (0..9)
        .map(|i| {
            key(
                id_a,
                dir_a.path(),
                &format!("graph-{i}"),
                RoleFilter::PRODUCTION,
            )
        })
        .collect();
    let vals: Vec<Arc<RoleCrateGraph>> = (0..9)
        .map(|_| Arc::new(RoleCrateGraph::default()))
        .collect();

    for i in 0..8 {
        assert!(Arc::ptr_eq(
            &cache.insert(keys[i].clone(), Arc::clone(&vals[i])),
            &vals[i]
        ));
    }
    assert_eq!(cache.len(), 8);
    // Touch key[0] so key[1] becomes the LRU victim.
    assert!(Arc::ptr_eq(&cache.get(&keys[0]).expect("hit 0"), &vals[0]));

    cache.insert(keys[8].clone(), Arc::clone(&vals[8]));
    assert_eq!(cache.len(), 8);
    assert!(cache.get(&keys[1]).is_none());
    assert!(cache.get(&keys[0]).is_some());
    assert!(cache.get(&keys[8]).is_some());

    let k_tests = key(
        id_a,
        dir_a.path(),
        "graph-8",
        RoleFilter {
            include_tests: true,
            include_examples: false,
        },
    );
    let k_other_ws = key(id_b, dir_b.path(), "graph-8", RoleFilter::PRODUCTION);
    assert!(cache.get(&k_tests).is_none());
    assert!(cache.get(&k_other_ws).is_none());
}
