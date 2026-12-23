use super::*;
use rmc_graph_model::{
    ExtractionModel, FunctionSignature, Node, ReferenceKind, Usage, UsageCategory, workspace_hash,
};
use std::collections::{BTreeMap, HashMap};

fn nid(byte0: u8) -> NodeId {
    let mut bytes = [0u8; 32];
    bytes[0] = byte0;
    NodeId::from_raw_bytes(bytes)
}

fn adj_closure(map: HashMap<NodeId, Vec<NodeId>>) -> impl Fn(NodeId) -> Vec<NodeId> {
    move |n: NodeId| map.get(&n).cloned().unwrap_or_default()
}

#[test]
fn self_loop_emits_one_cycle_of_length_one() {
    let a = nid(1);
    let mut g = HashMap::new();
    g.insert(a, vec![a]);
    let cycles = find_cycles_from(a, 5, adj_closure(g));
    assert_eq!(cycles.len(), 1);
    assert_eq!(cycles[0], vec![a]);
}

#[test]
fn mutual_two_cycle() {
    let a = nid(1);
    let b = nid(2);
    let mut g = HashMap::new();
    g.insert(a, vec![b]);
    g.insert(b, vec![a]);
    let cycles = find_cycles_from(a, 5, adj_closure(g));
    assert_eq!(cycles.len(), 1);
    assert_eq!(cycles[0], vec![a, b]);
}

#[test]
fn three_cycle() {
    let a = nid(1);
    let b = nid(2);
    let c = nid(3);
    let mut g = HashMap::new();
    g.insert(a, vec![b]);
    g.insert(b, vec![c]);
    g.insert(c, vec![a]);
    let cycles = find_cycles_from(a, 5, adj_closure(g));
    assert_eq!(cycles.len(), 1);
    assert_eq!(cycles[0], vec![a, b, c]);
}

#[test]
fn no_cycle_terminal() {
    let a = nid(1);
    let b = nid(2);
    let mut g = HashMap::new();
    g.insert(a, vec![b]);
    let cycles = find_cycles_from(a, 5, adj_closure(g));
    assert!(cycles.is_empty());
}

#[test]
fn depth_bounded_excludes_long_cycle() {
    let a = nid(1);
    let b = nid(2);
    let c = nid(3);
    let d = nid(4);
    let mut g = HashMap::new();
    g.insert(a, vec![b]);
    g.insert(b, vec![c]);
    g.insert(c, vec![d]);
    g.insert(d, vec![a]);
    let cycles = find_cycles_from(a, 3, adj_closure(g));
    assert!(cycles.is_empty());
}

#[test]
fn branching_emits_two_cycles() {
    let a = nid(1);
    let b = nid(2);
    let c = nid(3);
    let mut g = HashMap::new();
    g.insert(a, vec![b, c]);
    g.insert(b, vec![a]);
    g.insert(c, vec![a]);
    let cycles = find_cycles_from(a, 5, adj_closure(g));
    assert_eq!(cycles.len(), 2);
    assert!(cycles.contains(&vec![a, b]));
    assert!(cycles.contains(&vec![a, c]));
}

#[test]
fn canonicalize_rotates_to_lowest_first() {
    let a = nid(1);
    let b = nid(2);
    let c = nid(3);
    let got = canonicalize_cycle(vec![b, c, a]);
    assert_eq!(got, vec![a, b, c]);
}

#[test]
fn canonicalize_single_element_is_identity() {
    let a = nid(7);
    let got = canonicalize_cycle(vec![a]);
    assert_eq!(got, vec![a]);
}

fn test_tempdir_under_target(prefix: &str) -> tempfile::TempDir {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|dir| dir.join("Cargo.lock").is_file())
        .expect("workspace root")
        .join("target/test-data/graph-audits");
    std::fs::create_dir_all(&base).expect("create target/test-data/graph-audits");
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(std::fs::canonicalize(&base).expect("canonicalize test-data"))
        .expect("create tempdir under target/test-data")
}

fn opts(
    crate_id_filter: Option<NodeId>,
    admitted: Option<BTreeSet<NodeId>>,
    max_cycle_length: usize,
) -> RecursionOpts {
    RecursionOpts {
        crate_id_filter,
        admitted,
        max_cycle_length,
    }
}

struct RecursionFixture {
    root: tempfile::TempDir,
    model: ExtractionModel,
}

impl RecursionFixture {
    fn new(prefix: &str) -> Self {
        let root = test_tempdir_under_target(prefix);
        let ws = root.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(root.path().join("art")).unwrap();
        let ws_id = NodeId::from_components(&[prefix, "ws"]);
        let model = ExtractionModel {
            workspace_hash: workspace_hash(&ws),
            workspace_root: ws,
            workspace_id: ws_id,
            nodes: BTreeMap::new(),
            bindings: Vec::new(),
            usages: Vec::new(),
            contains: Vec::new(),
            signatures: Vec::new(),
            statics: Vec::new(),
            semantic_facts: Default::default(),
            trait_implementation_sets: Vec::new(),
        };
        let mut fx = Self { root, model };
        fx.put_node(ws_id, NodeKind::Workspace, "ws", None, None);
        fx
    }

    fn put_node(
        &mut self,
        id: NodeId,
        kind: NodeKind,
        qname: &str,
        krate: Option<NodeId>,
        parent: Option<NodeId>,
    ) -> &mut Node {
        if let Some(p) = parent {
            self.model.contains.push((p, id));
        }
        self.model.nodes.entry(id).or_insert(Node {
            id,
            kind,
            display_name: qname.rsplit("::").next().unwrap_or(qname).into(),
            qualified_name: qname.into(),
            crate_id: krate,
            parent_id: parent,
            item_kind: None,
            file: None,
            span: None,
            module_source_file: None,
            module_child_dir: None,
            visibility: (kind != NodeKind::Workspace).then(|| "pub".into()),
            attributes: Vec::new(),
            crate_target_kind: (kind == NodeKind::Crate).then(|| "lib".into()),
        })
    }

    fn add_crate(&mut self, name: &str, fns: &[(NodeId, &str)]) -> NodeId {
        let rel = format!("{name}/src/lib.rs");
        let text = "pub fn placeholder_body() { let _ = 0u8; }\n".repeat(16);
        let full = self.model.workspace_root.join(&rel);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, &text).unwrap();
        let cid = NodeId::from_components(&[&self.model.workspace_hash, "crate", name]);
        let mid = NodeId::from_components(&[&self.model.workspace_hash, "mod", name]);
        let ws = self.model.workspace_id;
        self.put_node(cid, NodeKind::Crate, name, Some(cid), Some(ws));
        let m = self.put_node(mid, NodeKind::Module, name, Some(cid), Some(cid));
        m.file = Some(rel.clone());
        m.module_source_file = Some(rel.clone());
        m.module_child_dir = Some(format!("{name}/src"));
        m.span = Some((0, text.len() as u32));
        for (slot, &(id, fn_name)) in fns.iter().enumerate() {
            let qname = format!("{name}::{fn_name}");
            let n = self.put_node(id, NodeKind::Item, &qname, Some(cid), Some(mid));
            n.item_kind = Some(ItemKind::Function);
            n.file = Some(rel.clone());
            n.span = Some((slot as u32 * 20, slot as u32 * 20 + 18));
            self.model.signatures.push((
                id,
                FunctionSignature {
                    is_async: false,
                    self_param: None,
                    params: Vec::new(),
                    return_type: "()".into(),
                    generics: Vec::new(),
                },
            ));
        }
        cid
    }

    fn add_call(&mut self, caller: NodeId, target: NodeId, kind: ReferenceKind) {
        let node = &self.model.nodes[&caller];
        let start = node.span.unwrap().0;
        self.model.usages.push(Usage {
            target,
            consumer_module: node.parent_id.unwrap(),
            file: node.file.clone().unwrap(),
            start,
            end: start + 4,
            category: UsageCategory::Read,
            reference_kind: kind,
            consumer_function: Some(caller),
        });
    }

    fn seal(self) -> (tempfile::TempDir, OpenedSnapshot) {
        let snap =
            rmc_graph_store::persist_test_model_at(&self.root.path().join("art"), &self.model)
                .unwrap();
        (self.root, snap)
    }
}

#[test]
fn cross_crate_cycle_with_lower_out_of_scope_id_matches_unscoped_and_isolates_unrelated_crates() {
    use ReferenceKind::{DirectCall, UnresolvedReference};

    let mut fx = RecursionFixture::new("issue38-cross-crate-");
    // Out-of-scope crate_b nodes deliberately have LOWER NodeIds than crate_a (`0x10 < 0x15 < 0x20`).
    let (v_low, v_far, b_only) = (nid(0x10), nid(0x15), nid(0x18));
    let (u1, u2, a_leaf, a_no_sig, a_ref) = (nid(0x20), nid(0x30), nid(0x40), nid(0x50), nid(0x60));
    let (c1, c2) = (nid(0x70), nid(0x71));

    fx.add_crate(
        "crate_b",
        &[(v_low, "v_low"), (v_far, "v_far"), (b_only, "b_only")],
    );
    let crate_a_id = fx.add_crate(
        "crate_a",
        &[
            (u1, "u1"),
            (u2, "u2"),
            (a_leaf, "leaf"),
            (a_no_sig, "no_sig"),
            (a_ref, "ref_only"),
        ],
    );
    fx.add_crate("crate_c", &[(c1, "c1"), (c2, "c2")]);
    fx.model.signatures.retain(|(id, _)| *id != a_no_sig);

    for (from, to) in [
        (u1, v_low),
        (v_low, u1),
        (u2, v_low),
        (v_low, u2),
        (u2, u1),
        (v_low, v_far),
        (v_far, u1),
        (u1, a_leaf),
        (u1, a_no_sig),
        (a_no_sig, u1),
        (a_no_sig, a_no_sig),
        (u1, a_ref),
        (b_only, b_only),
        (c1, c2),
        (c2, c1),
    ] {
        fx.add_call(from, to, DirectCall);
    }
    fx.add_call(a_ref, u1, UnresolvedReference);

    let (_guard, snap) = fx.seal();
    let crate_a_fns = BTreeSet::from([u1, u2, a_leaf, a_no_sig, a_ref]);
    let excluded = BTreeSet::from([b_only, c1, c2]);

    for max_len in [2usize, 3, 5] {
        let (scoped, s_trace) =
            recursion_check_traced(&snap, opts(Some(crate_a_id), None, max_len)).unwrap();
        let (unscoped, u_trace) = recursion_check_traced(&snap, opts(None, None, max_len)).unwrap();
        let expected: Vec<Vec<NodeId>> = unscoped
            .iter()
            .filter(|c| c.fns.iter().any(|id| crate_a_fns.contains(id)))
            .map(|c| c.fns.clone())
            .collect();
        let actual: Vec<Vec<NodeId>> = scoped.iter().map(|c| c.fns.clone()).collect();
        assert_eq!(actual, expected, "parity mismatch at max_len={max_len}");
        assert_eq!(
            (s_trace.full_nodes_scans, s_trace.full_signatures_scans),
            (0, 0)
        );
        assert_eq!(u_trace.full_nodes_scans, 0);
        for touched in [
            &s_trace.usage_lookups,
            &s_trace.signature_lookups,
            &s_trace.anchor_lookups,
            &s_trace.node_lookups,
        ] {
            assert!(touched.is_disjoint(&excluded));
        }
        assert!(!s_trace.signature_lookups.contains(&a_leaf));
        assert!(!s_trace.anchor_lookups.contains(&a_leaf));
        assert!(!u_trace.anchor_lookups.contains(&a_leaf));
        assert!(
            actual
                .iter()
                .all(|c| !c.contains(&a_no_sig) && !c.contains(&a_ref))
        );
        if max_len == 2 {
            assert_eq!(actual.len(), 2, "{actual:?}");
            assert!(actual.contains(&vec![v_low, u1]) && actual.contains(&vec![v_low, u2]));
            assert!(!s_trace.usage_lookups.contains(&v_far));
        } else {
            assert_eq!(actual.len(), 4, "{actual:?}");
            assert!(actual.contains(&vec![v_low, u2, u1]));
            assert!(actual.contains(&vec![v_low, v_far, u1]));
        }
    }

    let (z1, t1) = recursion_check_traced(&snap, opts(Some(crate_a_id), None, 0)).unwrap();
    let (z2, t2) = recursion_check_traced(&snap, opts(None, None, 0)).unwrap();
    let (z3, t3) = recursion_check_traced(&snap, opts(None, Some(BTreeSet::new()), 5)).unwrap();
    assert!(z1.is_empty() && t1.usage_lookups.is_empty());
    assert!(z2.is_empty() && t2.full_signatures_scans == 0);
    assert!(z3.is_empty() && t3.usage_lookups.is_empty());
    assert!(recursion_check(&snap, opts(Some(nid(0xff)), Some(BTreeSet::new()), 0)).is_err());
}

#[test]
fn real_workspace_async_methods_multi_target_coalescing_and_runner_parity() {
    use rmc_graph_build::native::{build_declaration_graph, plan_workspace};
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};

    let root = test_tempdir_under_target("issue38-real-ws-");
    let (ws_dir, art_dir) = (root.path().join("ws"), root.path().join("art"));
    for dir in [ws_dir.join("src"), ws_dir.join("examples"), art_dir.clone()] {
        std::fs::create_dir_all(dir).unwrap();
    }
    for (rel, body) in [
        (
            "Cargo.toml",
            "[workspace]\n[package]\nname='rec-fixture'\nversion='0.1.0'\nedition='2024'\n\
             [[test]]\nname='shared-lib'\npath='src/lib.rs'\n\
             [[example]]\nname='other'\npath='examples/other.rs'\n",
        ),
        (
            "src/lib.rs",
            "pub struct Worker;\nimpl Worker { pub fn spin(&self) { self.spin(); } }\n\
             pub async fn ping() { pong().await; }\npub async fn pong() { ping().await; }\n\
             pub fn tri_a() { tri_b(); }\npub fn tri_b() { tri_c(); }\npub fn tri_c() { tri_a(); }\n\
             #[cfg(test)]\npub fn test_self() { test_self(); }\n",
        ),
        (
            "examples/other.rs",
            "fn ex_loop() { ex_loop(); }\nfn main() { ex_loop(); }\n",
        ),
    ] {
        std::fs::write(ws_dir.join(rel), body).unwrap();
    }

    let ws = WorkspaceRoot::open(&ws_dir).unwrap().handle();
    let graph = build_declaration_graph(&ws, &plan_workspace(&ws).unwrap()).unwrap();
    let art = ArtifactRoot::open(&art_dir).unwrap().handle();
    let store = GraphStoreRoot::new(art)
        .unwrap()
        .for_workspace(&ws)
        .unwrap();
    persist_sealed_graph(&store, "rec-fixture", &graph, "issue38", "test", "all").unwrap();
    let snap = open_current(&store).unwrap().unwrap();
    let lib_crate = crate::resolve_crate_filter(&snap, Some("rec_fixture"))
        .unwrap()
        .unwrap();

    for (crate_name, filter, max_len, expected_len) in [
        (Some("rec_fixture"), Some(lib_crate), 2usize, 3usize),
        (Some("rec_fixture"), Some(lib_crate), 3usize, 4usize),
        (None, None, 3usize, 5usize),
    ] {
        let direct = recursion_check(&snap, opts(filter, None, max_len)).unwrap();
        let runner = crate::run_recursion_check(
            &snap,
            crate::RecursionCheckOptions {
                crate_name: crate_name.map(str::to_owned),
                max_cycle_length: Some(max_len),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(runner.cycles.len(), expected_len, "{runner:#?}");
        let direct_rows: Vec<_> = direct
            .iter()
            .map(|c| {
                (
                    c.cycle_length,
                    c.direct_recursion,
                    enclosing_fn_qualified_names(&snap, &c.fns).unwrap(),
                )
            })
            .collect();
        let runner_rows: Vec<_> = runner
            .cycles
            .iter()
            .map(|c| (c.cycle_length, c.direct_recursion, c.fns.clone()))
            .collect();
        assert_eq!(runner_rows, direct_rows);
        assert!(
            runner_rows
                .windows(2)
                .all(|w| (w[0].0, w[0].2[0].as_str()) <= (w[1].0, w[1].2[0].as_str()))
        );
        if crate_name.is_none() {
            assert!(runner.cycles.iter().any(|c| c.fns == ["other::ex_loop"]));
        }
    }
}
