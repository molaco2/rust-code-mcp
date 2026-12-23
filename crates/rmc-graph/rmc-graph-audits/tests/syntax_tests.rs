use super::*;

fn macro_of(source: &str) -> syn::Macro {
    let expression: syn::Expr = syn::parse_str(source).expect("parse");
    match expression {
        syn::Expr::Macro(mac) => mac.mac,
        other => panic!("not a macro: {other:?}"),
    }
}

/// On-point slice 5 (root cause 6.6): the arguments of a macro call are read as expressions.
#[test]
fn macro_arguments_are_read_as_expressions() {
    let assert = macro_of("assert_eq!(unsafe { f() }, 0, \"{}\", x)");
    let arguments = macro_argument_expressions(&assert);
    assert_eq!(arguments.len(), 4);
    assert!(matches!(arguments[0], syn::Expr::Unsafe(_)));
    let repeat = macro_of("vec![mpsc::channel::<u8>(1); 2]");
    assert_eq!(macro_argument_expressions(&repeat).len(), 2);
    let named = macro_of("format!(\"{x}\", x = 1)");
    assert_eq!(macro_argument_expressions(&named).len(), 2);
    let rules = macro_of("select! { a = f() => {}, }");
    assert!(macro_argument_expressions(&rules).is_empty());
}

/// On-point slice 5 (4b's question): a macro output made only of trait impls (every built-in
/// derive header, and serde's `const _` wrapper) declares no item that the item audits check.
#[test]
fn an_output_of_trait_impls_declares_no_item() {
    let items = |source: &str| syn::parse_file(source).expect("parse").items;
    assert!(declares_only_trait_impls(&items(
        "#[automatically_derived] impl ::core::fmt::Debug for A { fn fmt(&self) {} }"
    )));
    assert!(declares_only_trait_impls(&items(
        "const _: () = { extern crate serde as _serde; impl _serde::Serialize for A {} };"
    )));
    assert!(!declares_only_trait_impls(&items(
        "impl A { pub fn new() {} }"
    )));
    assert!(!declares_only_trait_impls(&items(
        "pub struct Builder; impl Clone for Builder {}"
    )));
    assert!(!declares_only_trait_impls(&[]));
}

#[test]
fn cfg_test_and_test_fn_attrs_handle_nesting_and_negation() {
    let attrs = |src: &str| {
        let syn::Item::Fn(item) = syn::parse_str::<syn::Item>(src).expect("parse") else {
            panic!("expected fn");
        };
        item.attrs
    };
    for (src, expect_cfg) in [
        ("#[cfg(test)] fn f() {}", true),
        ("#[cfg(all(test, feature = \"a\"))] fn f() {}", true),
        ("#[cfg(all(feature = \"a\", test))] fn f() {}", true),
        (
            "#[cfg(all(unix, all(feature = \"a\", test)))] fn f() {}",
            true,
        ),
        ("#[cfg(not(test))] fn f() {}", false),
        ("#[cfg(all(not(test), feature = \"a\"))] fn f() {}", false),
        ("#[cfg(any(test, custom_flag))] fn f() {}", false),
        ("#[cfg(test_mode)] fn f() {}", false),
    ] {
        assert_eq!(cfg_test(&attrs(src)), expect_cfg, "{src}");
    }
    assert!(is_test_fn_attr(&attrs("#[test] fn f() {}")));
    assert!(is_test_fn_attr(&attrs("#[tokio::test] async fn f() {}")));
    assert!(!is_test_fn_attr(&attrs(
        "#[cfg_attr(test, test)] fn f() {}"
    )));

    let mut file = syn::parse_file(
        "pub fn keep() { #[cfg(test)] { a.unwrap(); } #[cfg(not(test))] { b.unwrap(); } }\n\
         #[cfg(test)] mod tests { fn helper() { c.unwrap(); } }\n\
         #[test] fn standalone() { d.expect(\"x\"); }\n",
    )
    .expect("parse");
    prune_test_syntax(&mut file);
    assert_eq!(file.items.len(), 1);
    let syn::Item::Fn(keep) = &file.items[0] else {
        panic!("expected keep");
    };
    assert_eq!(keep.block.stmts.len(), 1);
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

struct UnitSpec<'a> {
    crate_name: &'a str,
    root: &'a str,
    files: &'a [(&'a str, &'a str)],
    deps: &'a [(&'a str, &'a str)],
}

fn load_syntax_ctx<'a>(
    snapshot: &'a OpenedSnapshot,
    filter: Option<NodeId>,
    caps: &[SemanticCapability],
) -> AuditContext<'a> {
    AuditContext::load_admitted_with(snapshot, filter, None, caps, AuditLoadOptions::SYNTAX_SCAN)
        .unwrap()
}

fn build_multi_crate_snapshot(
    prefix: &str,
    units: &[UnitSpec<'_>],
) -> (tempfile::TempDir, OpenedSnapshot) {
    use rmc_graph_build::native::{
        CompilationDomain, build_declaration_graph, plan_from_unit_inputs,
    };
    use rmc_graph_build::unit_inputs::{
        GeneratedInputs, InputCompleteness, ProducerIdentity, SourceDiscovery, SourceOwnership,
        SourceRootInput, UNIT_INPUT_SCHEMA, UnitInputSet, UnitInputs,
    };
    use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
    use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};

    let root = test_tempdir_under_target(prefix);
    let ws_dir = root.path().join("workspace");
    let art_dir = root.path().join("artifacts");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::create_dir_all(&art_dir).unwrap();

    let mut unit_inputs = Vec::with_capacity(units.len());
    for unit in units {
        let mut sources = BTreeMap::new();
        let mut discovery = Vec::new();
        for &(rel_path, content) in unit.files {
            let full = ws_dir.join(rel_path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, content).unwrap();
            sources.insert(
                rel_path.to_string(),
                Sha256::digest(content.as_bytes()).into(),
            );
            if rel_path != unit.root
                && let Some(stem) = rel_path.strip_suffix(".rs")
            {
                discovery.push(SourceDiscovery::Absent {
                    path: format!("{stem}/mod.rs"),
                });
            }
        }
        let dependency_aliases = unit
            .deps
            .iter()
            .map(|(alias, dep_unit)| ((*alias).to_string(), (*dep_unit).to_string()))
            .collect();
        unit_inputs.push(UnitInputs {
            external_aliases: Default::default(),
            cfg_profile: None,
            external_names: Default::default(),
            id: unit.crate_name.into(),
            package_id: format!("{}@0.1.0", unit.crate_name),
            package_name: unit.crate_name.into(),
            crate_name: unit.crate_name.into(),
            target_name: unit.crate_name.into(),
            target_kind: "lib".into(),
            source_root: "workspace".into(),
            root: unit.root.into(),
            edition: "2024".into(),
            target_triple: "fixture-target".into(),
            domain: CompilationDomain::Target,
            cfg: Default::default(),
            cfg_completeness: InputCompleteness::Complete,
            features: Default::default(),
            check_cfg: Default::default(),
            semantic_options: Default::default(),
            dependency_aliases,
            sources,
            discovery,
            generated: GeneratedInputs {
                completeness: InputCompleteness::Complete,
                ..Default::default()
            },
        });
    }

    let workspace = WorkspaceRoot::open(&ws_dir).unwrap().handle();
    let inputs = UnitInputSet {
        schema: UNIT_INPUT_SCHEMA,
        producer: ProducerIdentity {
            producer: "audit-fixture-v1".into(),
            compiler: "fixture-compiler".into(),
            bridge: "fixture-bridge".into(),
        },
        host_triple: "fixture-host".into(),
        target_triple: "fixture-target".into(),
        declared_digest: None,
        cfg_profiles: Default::default(),
        external_packages: Default::default(),
        source_roots: vec![SourceRootInput {
            id: "workspace".into(),
            path: ws_dir.to_str().unwrap().into(),
            ownership: SourceOwnership::Workspace,
        }],
        units: unit_inputs,
    };
    let plan = plan_from_unit_inputs(&workspace, &inputs).unwrap();
    let graph = build_declaration_graph(&workspace, &plan).unwrap();
    let store = GraphStoreRoot::new(ArtifactRoot::open(&art_dir).unwrap().handle())
        .unwrap()
        .for_workspace(&workspace)
        .unwrap();
    persist_sealed_graph(
        &store,
        prefix,
        &graph,
        "issue37-test",
        "test",
        "all-targets",
    )
    .unwrap();
    let snapshot = open_current(&store).unwrap().unwrap();
    (root, snapshot)
}

fn issue37_multi_crate_fixture() -> (tempfile::TempDir, OpenedSnapshot) {
    let crate_a_files: &[(&str, &str)] = &[
        (
            "crate_a/src/lib.rs",
            "pub mod channels;\npub mod bodies;\npub mod unsafety;\npub mod clean_one;\npub mod clean_two;\npub mod broken;\n",
        ),
        (
            "crate_a/src/channels.rs",
            "\
use flume::unbounded as mk_flume;\n\
use tokio::sync::{broadcast, mpsc, oneshot, watch};\n\
pub fn make_all() {\n\
    let _ = flume::unbounded::<u8>();\n\
    let _ = flume::bounded::<u8>(16);\n\
    let _ = mk_flume::<u8>();\n\
    let _ = crossbeam_channel::unbounded::<u8>();\n\
    let _ = crossbeam_channel::bounded::<u8>(8);\n\
    let _ = std::sync::mpsc::channel::<u8>();\n\
    let _ = std::sync::mpsc::sync_channel::<u8>(32);\n\
    let _ = mpsc::channel::<u8>(4);\n\
    let _ = mpsc::unbounded_channel::<u8>();\n\
    let _ = oneshot::channel::<u8>();\n\
    let _ = broadcast::channel::<u8>(8);\n\
    let _ = watch::channel(0u8);\n\
}\n",
        ),
        (
            "crate_a/src/bodies.rs",
            "\
pub fn patterns() {\n\
    let _ = Some(1u8).unwrap();\n\
    let _ = Some(1u8).expect(\"ok\");\n\
    let _ = unsafe { Some(1u8).unwrap_unchecked() };\n\
    panic!(\"boom\");\n\
    loop { let _ = 1; }\n\
}\n\
pub async fn guarded(mutex: Lock) {\n\
    let _guard = mutex.lock();\n\
    work().await;\n\
}\n\
pub fn rec() { rec(); }\n\
pub fn rec_alias() { (rec_alias as fn())(); }\n\
pub fn cast_it() { unsafe { let _: u8 = std::mem::transmute(0u8); } }\n",
        ),
        (
            "crate_a/src/unsafety.rs",
            "\
pub unsafe trait Marker {}\n\
unsafe impl Marker for () {}\n\
pub unsafe fn raw_fn() {}\n\
pub fn block_fn() {\n\
    // SAFETY: test block\n\
    unsafe { let _ = 1; }\n\
}\n",
        ),
        (
            "crate_a/src/clean_one.rs",
            "pub fn add(a: u32, b: u32) -> u32 { a + b }\n",
        ),
        (
            "crate_a/src/clean_two.rs",
            "pub struct Pair { pub left: i32, pub right: i32 }\n",
        ),
        ("crate_a/src/broken.rs", "pub fn broken( {\n"),
    ];
    let crate_b_files: &[(&str, &str)] = &[
        (
            "crate_b/src/lib.rs",
            "\
pub mod helper;\n\
pub fn b_entry() {\n\
    helper::b_callee();\n\
    helper::b_rec();\n\
    let _ = std::sync::mpsc::channel::<u8>();\n\
    unsafe { let _ = 1; }\n\
}\n",
        ),
        (
            "crate_b/src/helper.rs",
            "\
pub fn b_callee() { let _ = Some(1u8).unwrap(); }\n\
pub fn b_rec() { b_rec(); }\n\
pub fn b_cast() { unsafe { let _: u8 = std::mem::transmute(0u8); } }\n",
        ),
    ];
    build_multi_crate_snapshot(
        "issue37-multi-",
        &[
            UnitSpec {
                crate_name: "crate_a",
                root: "crate_a/src/lib.rs",
                files: crate_a_files,
                deps: &[],
            },
            UnitSpec {
                crate_name: "crate_b",
                root: "crate_b/src/lib.rs",
                files: crate_b_files,
                deps: &[],
            },
        ],
    )
}

#[test]
fn parallel_map_ordered_preserves_input_order_and_earliest_error() {
    let inputs: Vec<usize> = (0..32).collect();
    let seq =
        parallel_map_ordered_with_workers(&inputs, 1, || Ok(()), |(), &x| Ok(x * 3 + 1)).unwrap();
    let par =
        parallel_map_ordered_with_workers(&inputs, 4, || Ok(()), |(), &x| Ok(x * 3 + 1)).unwrap();
    assert_eq!(par, seq);

    let err = parallel_map_ordered_with_workers(
        &inputs,
        4,
        || Ok(()),
        |(), &x| {
            if x == 5 || x == 12 {
                anyhow::bail!("fail-{x}");
            }
            Ok(x)
        },
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "fail-5");

    let tiny = [10usize, 20, 30];
    let tiny_out =
        parallel_map_ordered_with_workers(&tiny, 4, || Ok(()), |(), &x| Ok(x + 1)).unwrap();
    assert_eq!(tiny_out, [11, 21, 31]);

    // L2: empty input returns immediately without calling init_worker.
    let init_calls = AtomicUsize::new(0);
    let empty: [usize; 0] = [];
    let empty_out = parallel_map_ordered_with_workers(
        &empty,
        4,
        || {
            init_calls.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
        |(), &x| Ok(x),
    )
    .unwrap();
    assert!(empty_out.is_empty());
    assert_eq!(init_calls.load(Ordering::Relaxed), 0);
}

fn assert_broken_parse_uncertainty(uncertainties: &[AuditUncertainty], label: &str) {
    assert!(
        uncertainties.iter().any(|u| {
            u.file.as_deref() == Some("crate_a/src/broken.rs") && u.reason == "audit_parse_error"
        }),
        "malformed file must preserve audit_parse_error in {label}: {uncertainties:#?}"
    );
}

fn assert_trace_isolated(ctx: &AuditContext<'_>, excluded: &BTreeSet<NodeId>) {
    assert_eq!(ctx.trace().full_nodes_scans.load(Ordering::Relaxed), 0);
    assert_eq!(ctx.trace().full_usages_scans.load(Ordering::Relaxed), 0);
    assert!(
        ctx.trace()
            .semantic_identity_nodes
            .lock()
            .unwrap()
            .is_disjoint(excluded)
    );
    assert!(
        ctx.trace()
            .usage_consumer_functions
            .lock()
            .unwrap()
            .is_disjoint(excluded)
    );
    assert!(
        ctx.trace()
            .usage_consumer_modules
            .lock()
            .unwrap()
            .is_disjoint(excluded)
    );
}

#[test]
fn parallel_scoped_audits_match_sequential_and_preserve_malformed_uncertainty() {
    let (_guard, snapshot) = issue37_multi_crate_fixture();
    let crate_a_id = crate::resolve_crate_filter(&snapshot, Some("crate_a"))
        .unwrap()
        .expect("crate_a id");

    for filter in [None, Some(crate_a_id)] {
        let chan_seq = crate::channel::run_with_workers(&snapshot, filter, None, false, 1).unwrap();
        let chan_par = crate::channel::run_with_workers(&snapshot, filter, None, false, 4).unwrap();
        assert_eq!(chan_par.findings, chan_seq.findings);
        assert_eq!(chan_par.uncertainties, chan_seq.uncertainties);
        assert_broken_parse_uncertainty(&chan_par.uncertainties, "channel");

        let unsafe_seq =
            crate::unsafe_blocks::run_with_workers(&snapshot, filter, None, false, 1).unwrap();
        let unsafe_par =
            crate::unsafe_blocks::run_with_workers(&snapshot, filter, None, false, 4).unwrap();
        assert_eq!(unsafe_par.findings, unsafe_seq.findings);
        assert_eq!(unsafe_par.uncertainties, unsafe_seq.uncertainties);
        assert_broken_parse_uncertainty(&unsafe_par.uncertainties, "unsafe");

        for pattern_set in [
            crate::fn_body::ALL_PATTERNS.iter().copied().collect(),
            HashSet::from(["self_recursion"]),
            HashSet::from(["transmute"]),
            HashSet::from(["unwrap"]),
        ] {
            let run = |w| {
                crate::fn_body::run_with_workers(
                    &snapshot,
                    filter,
                    None,
                    pattern_set.clone(),
                    false,
                    w,
                )
                .unwrap()
            };
            let (body_seq, body_par) = (run(1), run(4));
            assert_eq!(body_par.findings, body_seq.findings, "{pattern_set:?}");
            assert_eq!(
                body_par.uncertainties, body_seq.uncertainties,
                "{pattern_set:?}"
            );
            assert_broken_parse_uncertainty(&body_par.uncertainties, "fn_body");
        }
    }

    // Verify all expected channel kinds, all 8 fn_body patterns, and all 4 unsafe kinds in crate_a.
    let chan_a =
        crate::channel::run_with_workers(&snapshot, Some(crate_a_id), None, false, 4).unwrap();
    for expected_kind in [
        "flume_unbounded",
        "flume_bounded",
        "crossbeam_unbounded",
        "crossbeam_bounded",
        "std_mpsc",
        "std_sync_channel",
        "tokio_mpsc",
        "tokio_unbounded",
        "tokio_oneshot",
        "tokio_broadcast",
        "tokio_watch",
    ] {
        assert!(
            chan_a.findings.iter().any(|f| f.kind == expected_kind),
            "missing channel kind `{expected_kind}`: {:#?}",
            chan_a.findings
        );
    }
    assert_eq!(
        chan_a
            .findings
            .iter()
            .filter(|f| f.kind == "flume_unbounded")
            .count(),
        2,
        "direct flume::unbounded + aliased `use flume::unbounded as mk_flume`: {:#?}",
        chan_a.findings
    );

    let all_patterns: HashSet<&'static str> =
        crate::fn_body::ALL_PATTERNS.iter().copied().collect();
    let body_a =
        crate::fn_body::run_with_workers(&snapshot, Some(crate_a_id), None, all_patterns, false, 4)
            .unwrap();
    for pattern in crate::fn_body::ALL_PATTERNS {
        assert!(
            body_a.findings.iter().any(|f| f.pattern == *pattern),
            "missing fn_body pattern `{pattern}`: {:#?}",
            body_a.findings
        );
    }

    let unsafe_a =
        crate::unsafe_blocks::run_with_workers(&snapshot, Some(crate_a_id), None, false, 4)
            .unwrap();
    for kind in [
        rmc_graph_query::model::UnsafeKind::Block,
        rmc_graph_query::model::UnsafeKind::Function,
        rmc_graph_query::model::UnsafeKind::Trait,
        rmc_graph_query::model::UnsafeKind::Impl,
    ] {
        assert!(
            unsafe_a.findings.iter().any(|f| f.kind == kind),
            "missing unsafe kind {kind:?}: {:#?}",
            unsafe_a.findings
        );
    }
}

#[test]
fn scoped_crate_a_audit_never_touches_crate_b_identities_or_usages() {
    let (_guard, snapshot) = issue37_multi_crate_fixture();
    let crate_a_id = crate::resolve_crate_filter(&snapshot, Some("crate_a"))
        .unwrap()
        .expect("crate_a id");
    let crate_b_id = crate::resolve_crate_filter(&snapshot, Some("crate_b"))
        .unwrap()
        .expect("crate_b id");

    let txn = snapshot.read_txn().unwrap();
    let crate_b_nodes: BTreeSet<NodeId> = txn
        .nodes()
        .unwrap()
        .filter_map(Result::ok)
        .filter(|(_, node)| node.crate_id == Some(crate_b_id))
        .map(|(id, _)| id)
        .collect();
    drop(txn);
    assert!(!crate_b_nodes.is_empty());

    let mut body_ctx = load_syntax_ctx(&snapshot, Some(crate_a_id), CALL_AUDIT_CAPABILITIES);
    assert!(
        body_ctx
            .sources
            .iter()
            .all(|s| s.path.starts_with("crate_a/"))
    );
    let all_patterns: HashSet<&'static str> =
        crate::fn_body::ALL_PATTERNS.iter().copied().collect();
    let body_out =
        crate::fn_body::run_on_context_with_workers(&mut body_ctx, all_patterns, false, 4).unwrap();
    assert!(
        body_out
            .findings
            .iter()
            .all(|f| f.file.starts_with("crate_a/"))
    );
    assert!(
        !body_ctx
            .trace()
            .semantic_identity_nodes
            .lock()
            .unwrap()
            .is_empty()
            && !body_ctx
                .trace()
                .usage_consumer_functions
                .lock()
                .unwrap()
                .is_empty(),
        "crate_a call sites must exercise lazy semantic_identity and scoped usage lookup"
    );
    assert_trace_isolated(&body_ctx, &crate_b_nodes);

    let mut chan_ctx = load_syntax_ctx(&snapshot, Some(crate_a_id), CALL_AUDIT_CAPABILITIES);
    let chan_out = crate::channel::run_on_context_with_workers(&mut chan_ctx, false, 4).unwrap();
    assert!(
        chan_out
            .findings
            .iter()
            .all(|f| f.file.starts_with("crate_a/"))
    );
    assert_trace_isolated(&chan_ctx, &crate_b_nodes);

    let mut unsafe_ctx = load_syntax_ctx(&snapshot, Some(crate_a_id), SOURCE_AUDIT_CAPABILITIES);
    let unsafe_out =
        crate::unsafe_blocks::run_on_context_with_workers(&mut unsafe_ctx, false, 4).unwrap();
    assert!(
        unsafe_out
            .findings
            .iter()
            .all(|f| f.file.starts_with("crate_a/"))
    );
    assert_trace_isolated(&unsafe_ctx, &crate_b_nodes);
    assert!(
        unsafe_ctx
            .trace()
            .semantic_identity_nodes
            .lock()
            .unwrap()
            .is_empty()
    );
}

fn build_reexport_snapshot(
    prefix: &str,
    dep: (&str, &str, &str),
    reexport_src: &str,
    caller_src: &str,
) -> (tempfile::TempDir, OpenedSnapshot, NodeId) {
    let (guard, snapshot) = build_multi_crate_snapshot(
        prefix,
        &[
            UnitSpec {
                crate_name: dep.0,
                root: dep.1,
                files: &[(dep.1, dep.2)],
                deps: &[],
            },
            UnitSpec {
                crate_name: "reexport",
                root: "reexport/src/lib.rs",
                files: &[("reexport/src/lib.rs", reexport_src)],
                deps: &[(dep.0, dep.0)],
            },
            UnitSpec {
                crate_name: "caller",
                root: "caller/src/lib.rs",
                files: &[("caller/src/lib.rs", caller_src)],
                deps: &[("reexport", "reexport")],
            },
        ],
    );
    let caller_id = crate::resolve_crate_filter(&snapshot, Some("caller"))
        .unwrap()
        .expect("caller crate id");
    (guard, snapshot, caller_id)
}

#[test]
fn cross_file_reexport_channel_alias_detected_without_channel_keyword_in_caller() {
    let caller_src = "pub fn spawn_worker() { reexport::make_queue::<u8>(); }\n";
    let (_guard, snapshot, caller_id) = build_reexport_snapshot(
        "issue37-reexport-",
        ("flume", "flume/src/lib.rs", "pub fn unbounded<T>() {}\n"),
        "pub use flume::unbounded as make_queue;\n",
        caller_src,
    );
    assert!(!crate::channel::source_may_contain_channel(caller_src));
    let output =
        crate::channel::run_with_workers(&snapshot, Some(caller_id), None, false, 4).unwrap();
    assert!(
        output
            .findings
            .iter()
            .any(|f| f.file == "caller/src/lib.rs" && f.kind == "flume_unbounded" && !f.bounded),
        "resolved cross-crate re-export alias with zero keywords in caller must still be detected: {output:#?}"
    );
}

struct DraftBuilder {
    prefix: String,
    root: tempfile::TempDir,
    ws_dir: std::path::PathBuf,
    art_dir: std::path::PathBuf,
    ws_hash: String,
    ws_id: NodeId,
    nodes: BTreeMap<NodeId, Node>,
    contains: Vec<(NodeId, NodeId)>,
    usages: Vec<Usage>,
    facts: rmc_graph_model::SemanticFacts,
    files: Vec<(rmc_graph_model::SourceFileFact, String)>,
}

impl DraftBuilder {
    fn new(prefix: &str) -> Self {
        let root = test_tempdir_under_target(prefix);
        let (ws_dir, art_dir) = (root.path().join("workspace"), root.path().join("artifacts"));
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&art_dir).unwrap();
        let ws_hash = rmc_graph_model::workspace_hash(&ws_dir);
        let ws_id = NodeId::from_components(&[prefix, "ws"]);
        let mut nodes = BTreeMap::new();
        nodes.insert(
            ws_id,
            Self::node(ws_id, NodeKind::Workspace, "ws", None, None),
        );
        Self {
            prefix: prefix.to_owned(),
            root,
            ws_dir,
            art_dir,
            ws_hash,
            ws_id,
            nodes,
            contains: Vec::new(),
            usages: Vec::new(),
            facts: Default::default(),
            files: Vec::new(),
        }
    }

    fn node(
        id: NodeId,
        kind: NodeKind,
        qname: &str,
        krate: Option<NodeId>,
        parent: Option<NodeId>,
    ) -> Node {
        let name = qname.rsplit("::").next().unwrap_or(qname);
        Node {
            id,
            kind,
            display_name: name.into(),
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
        }
    }

    fn add_crate(
        &mut self,
        name: &str,
        rel_path: &str,
        text: &str,
    ) -> (NodeId, NodeId, rmc_graph_model::SourceFileFact) {
        let full = self.ws_dir.join(rel_path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(&full, text).unwrap();
        let crate_id = NodeId::from_components(&[&self.prefix, "crate", name]);
        self.nodes.insert(
            crate_id,
            Self::node(
                crate_id,
                NodeKind::Crate,
                name,
                Some(crate_id),
                Some(self.ws_id),
            ),
        );
        self.contains.push((self.ws_id, crate_id));
        let mod_id = self.add_module(crate_id, crate_id, name, rel_path, text.len());
        let ctx = [(crate_id, RustEdition::Rust2024)].into_iter().collect();
        let file = rmc_graph_model::SourceFileFact::new(&self.ws_hash, rel_path.into(), text, ctx)
            .unwrap();
        self.files.push((file.clone(), text.to_owned()));
        (crate_id, mod_id, file)
    }

    fn add_module(
        &mut self,
        krate: NodeId,
        parent: NodeId,
        qname: &str,
        path: &str,
        len: usize,
    ) -> NodeId {
        let id = NodeId::from_components(&[&self.prefix, "mod", qname]);
        let mut node = Self::node(id, NodeKind::Module, qname, Some(krate), Some(parent));
        let child_dir = std::path::Path::new(path)
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("src");
        node.file = Some(path.into());
        node.module_source_file = Some(path.into());
        node.module_child_dir = Some(child_dir.into());
        node.span = Some((0, len as u32));
        self.nodes.insert(id, node);
        self.contains.push((parent, id));
        id
    }

    fn add_fn(
        &mut self,
        id: NodeId,
        krate: NodeId,
        parent: NodeId,
        qname: &str,
        file: &str,
        span: (u32, u32),
    ) {
        let mut node = Self::node(id, NodeKind::Item, qname, Some(krate), Some(parent));
        node.item_kind = Some(ItemKind::Function);
        node.file = Some(file.into());
        node.span = Some(span);
        self.nodes.insert(id, node);
        self.contains.push((parent, id));
    }

    fn add_expansion(
        &mut self,
        unit: &rmc_graph_model::UnitKey,
        comp: NodeId,
        parent: Option<[u8; 32]>,
        call_site: (SourceFileId, u32, u32),
        text: &str,
        ordinal: u32,
    ) -> ([u8; 32], rmc_graph_model::SourceFileFact) {
        self.facts.expansion_units.insert(unit.id(), unit.clone());
        let mut origin = rmc_graph_model::ExpansionOriginFact {
            id: [0; 32],
            unit: unit.id(),
            compilation: comp,
            parent,
            definition: None,
            definition_identity: None,
            call_site: rmc_graph_model::SourceTokenSpan {
                file: call_site.0,
                start: call_site.1,
                end: call_site.2,
            },
            virtual_file: SourceFileId::from_raw_bytes([0; 32]),
            syntax_context: [(ordinal + 1) as u8; 32],
            ordinal,
            output_hash: rmc_graph_model::hex_encode(&Sha256::digest(text.as_bytes())),
            output_complete: true,
        };
        origin.id = origin.canonical_id();
        let ctx = [(comp, RustEdition::Rust2024)].into_iter().collect();
        let file =
            rmc_graph_model::SourceFileFact::new_virtual(&self.ws_hash, text, ctx, origin.id)
                .unwrap();
        origin.virtual_file = file.id;
        let id = origin.id;
        self.facts.expansion_origins.insert(id, origin);
        self.files.push((file.clone(), text.to_owned()));
        (id, file)
    }

    fn seal(self, capabilities: &[SemanticCapability]) -> (tempfile::TempDir, OpenedSnapshot) {
        use rmc_graph_model::{ExtractionModel, GraphDraft, SourceAnchor};
        use rmc_graph_store::{GraphStoreRoot, open_current, persist_sealed_graph};
        use rmc_workspace_fs::{ArtifactRoot, WorkspaceRoot};

        let model = ExtractionModel {
            workspace_root: self.ws_dir.clone(),
            workspace_hash: self.ws_hash,
            workspace_id: self.ws_id,
            nodes: self.nodes,
            bindings: Vec::new(),
            usages: self.usages,
            contains: self.contains,
            signatures: Vec::new(),
            statics: Vec::new(),
            semantic_facts: self.facts,
            trait_implementation_sets: Vec::new(),
        };
        let mut draft = GraphDraft::from_extraction_model(model).unwrap();
        let mut file_ids = HashMap::new();
        for (file, text) in self.files {
            file_ids.insert(file.path.clone(), file.id);
            let contexts: Vec<_> = file.contexts.keys().copied().collect();
            let file_id = file.id;
            draft.add_source_file(file, text).unwrap();
            for comp in contexts {
                for &cap in capabilities {
                    let scope = ResolutionScope::SourceFile {
                        file: file_id,
                        compilation: comp,
                    };
                    draft
                        .set_coverage(CoverageKey::new(scope, cap), CoverageState::Complete)
                        .unwrap();
                }
            }
        }
        for node in draft.nodes().values().cloned().collect::<Vec<_>>() {
            let (Some(path), Some((start, end))) = (node.file.as_ref(), node.span) else {
                continue;
            };
            let kind = if node.kind == NodeKind::Module {
                AnchorKind::Module
            } else {
                AnchorKind::Declaration
            };
            let anchor = SourceAnchor::new(file_ids[path], start, end, kind);
            draft.add_source_anchor(anchor.clone()).unwrap();
            draft.attach_node_anchor(node.id, anchor.id).unwrap();
            if node.kind == NodeKind::Item {
                for cap in [SemanticCapability::References, SemanticCapability::Calls] {
                    let key = CoverageKey::new(ResolutionScope::SemanticNode(node.id), cap);
                    draft.set_coverage(key, CoverageState::Complete).unwrap();
                }
            }
        }
        let graph = draft.seal().unwrap();
        let workspace = WorkspaceRoot::open(&self.ws_dir).unwrap().handle();
        let store = GraphStoreRoot::new(ArtifactRoot::open(&self.art_dir).unwrap().handle())
            .unwrap()
            .for_workspace(&workspace)
            .unwrap();
        persist_sealed_graph(&store, &self.prefix, &graph, "test", "test", "all-targets").unwrap();
        let snapshot = open_current(&store).unwrap().unwrap();
        (self.root, snapshot)
    }
}

#[test]
fn nested_expansion_with_intermediate_module_resolves_consumer_none_call() {
    use rmc_graph_build::native::{CompilationDomain, CompilationPlan};
    use rmc_graph_model::{ReferenceKind, UsageCategory};

    let mut b = DraftBuilder::new("issue37-nested-exp-");
    let (caller_id, root_mod_id, caller_file) =
        b.add_crate("caller", "caller/src/lib.rs", "outer!();\n");
    let flume_src = "pub fn unbounded() {}\n";
    let (flume_id, flume_mod_id, _) = b.add_crate("flume", "flume/src/lib.rs", flume_src);
    let flume_unbounded_id = NodeId::from_components(&["nested-exp", "funb"]);
    b.add_fn(
        flume_unbounded_id,
        flume_id,
        flume_mod_id,
        "flume::unbounded",
        "flume/src/lib.rs",
        (0, flume_src.len() as u32),
    );

    let unit_key = CompilationPlan {
        id: caller_id,
        package_id: "caller@0.1.0".into(),
        package_name: "caller".into(),
        crate_name: "caller".into(),
        target_name: "caller".into(),
        target_kind: "lib".into(),
        root: WorkspaceRel::new("caller/src/lib.rs").unwrap(),
        edition: RustEdition::Rust2024,
        enabled_features: BTreeSet::new(),
        build_script_cfg_unmodeled: false,
        dependency_aliases: BTreeMap::new(),
        cfg: BTreeSet::new(),
        target_triple: "fixture-target".into(),
        domain: CompilationDomain::Target,
        semantic_options: BTreeMap::new(),
    }
    .unit_key()
    .unwrap();

    let outer_src = "pub mod generated { inner!(); }\n";
    let inner_src = "pub const _SINK: () = { reexport::make_queue(); };\n";
    assert!(!crate::channel::source_may_contain_channel(inner_src));
    let (outer_id, outer_file) = b.add_expansion(
        &unit_key,
        caller_id,
        None,
        (caller_file.id, 0, 9),
        outer_src,
        0,
    );
    let inner_call_start = outer_src.find("inner!()").unwrap() as u32;
    let (_, inner_file) = b.add_expansion(
        &unit_key,
        caller_id,
        Some(outer_id),
        (outer_file.id, inner_call_start, inner_call_start + 8),
        inner_src,
        1,
    );

    let generated_mod_id = b.add_module(
        caller_id,
        root_mod_id,
        "caller::generated",
        &outer_file.path,
        outer_src.len(),
    );
    let callee_start = inner_src.find("reexport::make_queue").unwrap() as u32;
    b.usages.push(Usage {
        target: flume_unbounded_id,
        consumer_module: generated_mod_id,
        file: inner_file.path.clone(),
        start: callee_start,
        end: callee_start + "reexport::make_queue".len() as u32,
        category: UsageCategory::Read,
        reference_kind: ReferenceKind::DirectCall,
        consumer_function: None,
    });
    let (_guard, snapshot) = b.seal(CALL_AUDIT_CAPABILITIES);

    assert_ne!(inner_file.path, outer_file.path);
    assert_ne!(outer_file.path, "caller/src/lib.rs");
    let ctx = load_syntax_ctx(&snapshot, Some(caller_id), CALL_AUDIT_CAPABILITIES);
    let owner_files = ctx
        .worker_view()
        .unwrap()
        .expansion_owner_files(&inner_file.path)
        .unwrap();
    assert!(
        owner_files.contains(&inner_file.path)
            && owner_files.contains(&outer_file.path)
            && owner_files.contains("caller/src/lib.rs"),
        "expansion_owner_files must include inner, intermediate, and root files: {owner_files:#?}"
    );

    let seq = crate::channel::run_with_workers(&snapshot, Some(caller_id), None, false, 1).unwrap();
    let par = crate::channel::run_with_workers(&snapshot, Some(caller_id), None, false, 4).unwrap();
    assert_eq!(par.findings, seq.findings);
    assert_eq!(par.uncertainties, seq.uncertainties);
    assert!(
        par.findings
            .iter()
            .any(|f| f.file == inner_file.path && f.kind == "flume_unbounded" && !f.bounded),
        "nested expansion consumer=None re-export call must resolve via intermediate module: {par:#?}"
    );
}

#[test]
fn worker_audit_view_records_first_error_fail_closed() {
    let mut b = DraftBuilder::new("issue37-worker-err-");
    b.add_crate("demo", "demo/src/lib.rs", "pub fn f() {}\n");
    let (_guard, snapshot) = b.seal(CALL_AUDIT_CAPABILITIES);
    let ctx = load_syntax_ctx(&snapshot, None, CALL_AUDIT_CAPABILITIES);
    let mut worker = ctx.worker_view().unwrap();
    assert!(worker.take_error().is_ok());

    worker.record_error(anyhow::anyhow!("first storage failure"));
    worker.record_error(anyhow::anyhow!("second storage failure"));
    assert_eq!(
        worker.enclosing_function("demo/src/lib.rs", 0, 12),
        (None, None)
    );
    assert_eq!(
        worker.resolved_call_target("demo/src/lib.rs", 0, 12, None),
        None
    );
    assert!(!worker.enclosed_by_cfg_test(Some(NodeId::from_raw_bytes([1; 32]))));

    assert_eq!(
        worker.take_error().unwrap_err().to_string(),
        "first storage failure"
    );
    assert!(worker.take_error().is_ok());
}

#[test]
fn enclosing_function_prefers_innermost_nested_function_and_lowest_id_tiebreak() {
    let source =
        "pub fn outer() {\n    let _ = 1;\n    fn inner() { let _ = 2; }\n    inner();\n}\n";
    let outer_span = (0u32, source.len() as u32);
    let inner_start = source.find("fn inner()").unwrap() as u32;
    let inner_span = (
        inner_start,
        inner_start + "fn inner() { let _ = 2; }".len() as u32,
    );

    let mut b = DraftBuilder::new("issue37-nested-fn-");
    let (crate_id, mod_id, _) = b.add_crate("nested_demo", "src/lib.rs", source);
    let outer_id = NodeId::from_components(&["nested", "outer"]);
    let (inner_low, inner_high) = (
        NodeId::from_raw_bytes([0x10; 32]),
        NodeId::from_raw_bytes([0x20; 32]),
    );
    b.add_fn(
        outer_id,
        crate_id,
        mod_id,
        "nested_demo::outer",
        "src/lib.rs",
        outer_span,
    );
    b.add_fn(
        inner_low,
        crate_id,
        mod_id,
        "nested_demo::inner_low",
        "src/lib.rs",
        inner_span,
    );
    b.add_fn(
        inner_high,
        crate_id,
        mod_id,
        "nested_demo::inner_high",
        "src/lib.rs",
        inner_span,
    );
    let (_guard, snapshot) = b.seal(SOURCE_AUDIT_CAPABILITIES);

    let ctx = load_syntax_ctx(&snapshot, None, SOURCE_AUDIT_CAPABILITIES);
    let mut worker = ctx.worker_view().unwrap();
    let outer_stmt = source.find("let _ = 1;").unwrap() as u32;
    assert_eq!(
        worker.enclosing_function("src/lib.rs", outer_stmt, outer_stmt + 10),
        (Some(outer_id), Some("nested_demo::outer".to_string()))
    );
    let inner_stmt = source.find("let _ = 2;").unwrap() as u32;
    assert_eq!(
        worker.enclosing_function("src/lib.rs", inner_stmt, inner_stmt + 10),
        (Some(inner_low), Some("nested_demo::inner_low".to_string()))
    );
    assert_eq!(worker.take_error().ok(), Some(()));
}

#[test]
fn cross_file_reexport_transmute_alias_detected_without_transmute_keyword_in_caller() {
    let caller_src = "pub fn cast_value() { unsafe { let _: u8 = reexport::evil_cast(0u8); } }\n";
    let (_guard, snapshot, caller_id) = build_reexport_snapshot(
        "issue37-reexport-transmute-",
        (
            "core",
            "core/src/lib.rs",
            "pub mod mem { pub unsafe fn transmute<T, U>(_v: T) -> U { loop {} } }\n",
        ),
        "pub use core::mem::transmute as evil_cast;\n",
        caller_src,
    );
    let pats = HashSet::from(["transmute"]);
    assert!(!crate::fn_body::source_may_match_patterns(
        caller_src, &pats, false
    ));
    let run = |w| {
        crate::fn_body::run_with_workers(&snapshot, Some(caller_id), None, pats.clone(), false, w)
            .unwrap()
    };
    let (seq, par) = (run(1), run(4));
    assert_eq!(par.findings, seq.findings);
    assert_eq!(par.uncertainties, seq.uncertainties);
    assert!(
        par.findings
            .iter()
            .any(|f| f.file == "caller/src/lib.rs" && f.pattern == "transmute"),
        "resolved cross-crate re-export transmute alias with zero keyword in caller must be detected: {par:#?}"
    );
}
