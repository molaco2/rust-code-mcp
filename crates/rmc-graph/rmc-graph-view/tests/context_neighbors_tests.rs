use super::*;
use rmc_graph_model::{FunctionSignature, Param};

/// On-point slice 6b: a trait-impl member names the trait of a `goto` focus only through a path
/// that can name it, and its impl head is the name without the member.
#[test]
fn an_impl_member_names_a_trait_through_a_suffix_of_its_path() {
    let trait_path = "coord_tools::tool::Tool";
    for name in [
        "coord_tools::send_message::<SendMessageTool as Tool>::def",
        "coord_tools::<X as crate::tool::Tool>::def",
        "coord_tools::<X as tool::Tool>::execute",
        "app::<Y<T> as coord_tools::tool::Tool<'a>>::def",
    ] {
        assert!(written_trait_path_names(name, trait_path), "{name}");
    }
    for name in [
        "app::<X as other::Tool>::def",
        "app::<X as Display>::fmt",
        "app::X::def",
    ] {
        assert!(!written_trait_path_names(name, trait_path), "{name}");
    }
    assert_eq!(
        impl_head("coord_tools::send_message::<SendMessageTool as Tool>::def"),
        "coord_tools::send_message::<SendMessageTool as Tool>"
    );
}

#[test]
fn signature_summary_keeps_async_params_and_omits_unit_return() {
    let mut signature = FunctionSignature {
        is_async: true,
        self_param: None,
        params: vec![
            Param {
                name: "value".into(),
                ty: "u32".into(),
                by_ref: false,
                mutability: false,
            },
            Param {
                name: String::new(),
                ty: "&str".into(),
                by_ref: true,
                mutability: false,
            },
        ],
        return_type: "bool".into(),
        generics: Vec::new(),
    };
    assert_eq!(
        signature_summary(signature.clone()),
        "async fn(value: u32, &str) -> bool"
    );

    signature.is_async = false;
    signature.return_type = "()".into();
    assert_eq!(signature_summary(signature.clone()), "fn(value: u32, &str)");
    signature.return_type.clear();
    assert_eq!(signature_summary(signature), "fn(value: u32, &str)");
}

/// On-point slice 5b (defect `11 I-11`): the module and the self type of a trait-impl member.
#[test]
fn impl_member_host_gives_the_module_and_the_self_type() {
    assert_eq!(
        impl_member_host("config::paths::<DataDirError as std::fmt::Display>::fmt"),
        Some(("config::paths", Some("DataDirError")))
    );
    assert_eq!(
        impl_member_host("a::b::<Wrapper<T> as Clone>::clone"),
        Some(("a::b", Some("Wrapper")))
    );
    assert_eq!(
        impl_member_host("a::<&'a mut Thing as Trait>::f"),
        Some(("a", Some("Thing")))
    );
    assert_eq!(
        impl_member_host("a::<super::Thing as Trait>::f"),
        Some(("a", Some("Thing")))
    );
    assert_eq!(impl_member_host("a::<[u8] as Trait>::f"), Some(("a", None)));
    assert_eq!(impl_member_host("a::b::plain"), None);
}

/// Final-review `03/I-2` (and `04/I-7`): when a crate root (`agent`) has both a local child
/// module (`mod config;` -> `agent::config`) and an `extern crate` prelude binding of the same
/// name (`extern crate config` -> `config`), `agent::config` must stay in `goto` import neighbors
/// and resolve to `Location::Module` in `dependencies` trails, while the extern-crate prelude row
/// `config` stays hidden.
#[test]
fn local_module_matching_extern_crate_name_is_not_dropped_from_import_neighbors() {
    use std::collections::BTreeMap;

    use crate::test_support::id;
    use crate::{Location, NavigationTarget, Navigator, NeighborKind, TrailKind};
    use rmc_graph_model::{
        Binding, BindingKind, BindingVisibility, ExtractionModel, ItemKind, Namespace, Node,
        NodeKind, workspace_hash,
    };
    use rmc_graph_store::{
        compute_fingerprint, open_current, persist_complete_synthetic_model, test_graph_store,
    };

    let ws_root = tempfile::tempdir().expect("workspace tempdir");
    std::fs::create_dir_all(ws_root.path().join("crates/agent/src")).expect("agent dir");
    std::fs::create_dir_all(ws_root.path().join("crates/config/src")).expect("config dir");
    std::fs::write(
        ws_root.path().join("crates/agent/src/lib.rs"),
        "mod config;\npub use config::LocalCfg;\n",
    )
    .expect("write agent lib");
    std::fs::write(
        ws_root.path().join("crates/agent/src/config.rs"),
        "pub struct LocalCfg;\n",
    )
    .expect("write agent config");
    std::fs::write(
        ws_root.path().join("crates/config/src/lib.rs"),
        "pub struct ExtCfg;\n",
    )
    .expect("write config lib");

    let ws_id = id(1);
    let agent_crate = id(10);
    let agent_root = id(11);
    let agent_config_mod = id(12);
    let local_cfg = id(13);
    let config_crate = id(20);
    let config_root = id(21);

    let make_node = |node_id,
                     kind,
                     item_kind,
                     qualified_name: &str,
                     display_name: &str,
                     file: Option<&str>,
                     span,
                     crate_id,
                     parent_id| Node {
        id: node_id,
        kind,
        item_kind,
        qualified_name: qualified_name.to_string(),
        display_name: display_name.to_string(),
        file: file.map(ToString::to_string),
        span,
        crate_id,
        parent_id,
        module_source_file: (kind == NodeKind::Module)
            .then(|| file.map(ToString::to_string))
            .flatten(),
        module_child_dir: (kind == NodeKind::Module)
            .then(|| {
                file.and_then(|path| std::path::Path::new(path).parent())
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .flatten(),
        visibility: None,
        attributes: Vec::new(),
        crate_target_kind: None,
    };

    let mut nodes = BTreeMap::new();
    for node in [
        make_node(
            ws_id,
            NodeKind::Workspace,
            None,
            "ws",
            "ws",
            None,
            None,
            None,
            None,
        ),
        make_node(
            agent_crate,
            NodeKind::Crate,
            None,
            "agent",
            "agent",
            None,
            None,
            Some(agent_crate),
            Some(ws_id),
        ),
        make_node(
            agent_root,
            NodeKind::Module,
            None,
            "agent",
            "agent",
            Some("crates/agent/src/lib.rs"),
            Some((0, 38)),
            Some(agent_crate),
            Some(agent_crate),
        ),
        make_node(
            agent_config_mod,
            NodeKind::Module,
            None,
            "agent::config",
            "config",
            Some("crates/agent/src/config.rs"),
            Some((0, 21)),
            Some(agent_crate),
            Some(agent_root),
        ),
        make_node(
            local_cfg,
            NodeKind::Item,
            Some(ItemKind::Struct),
            "agent::config::LocalCfg",
            "LocalCfg",
            Some("crates/agent/src/config.rs"),
            Some((0, 20)),
            Some(agent_crate),
            Some(agent_config_mod),
        ),
        make_node(
            config_crate,
            NodeKind::Crate,
            None,
            "config",
            "config",
            None,
            None,
            Some(config_crate),
            Some(ws_id),
        ),
        make_node(
            config_root,
            NodeKind::Module,
            None,
            "config",
            "config",
            Some("crates/config/src/lib.rs"),
            Some((0, 19)),
            Some(config_crate),
            Some(config_crate),
        ),
    ] {
        nodes.insert(node.id, node);
    }

    let model = ExtractionModel {
        workspace_id: ws_id,
        workspace_root: ws_root.path().to_path_buf(),
        workspace_hash: workspace_hash(ws_root.path()).to_string(),
        nodes,
        bindings: vec![
            Binding {
                from_module: agent_root,
                visible_name: "config".into(),
                namespace: Namespace::Type,
                target: agent_config_mod,
                visibility: BindingVisibility::Private,
                kind: BindingKind::Declared,
                is_explicit_pub_use: false,
            },
            Binding {
                from_module: agent_root,
                visible_name: "config".into(),
                namespace: Namespace::Type,
                target: config_root,
                visibility: BindingVisibility::Crate(agent_crate),
                kind: BindingKind::ExternCrateImport,
                is_explicit_pub_use: false,
            },
            Binding {
                from_module: agent_root,
                visible_name: "LocalCfg".into(),
                namespace: Namespace::Type,
                target: local_cfg,
                visibility: BindingVisibility::Public,
                kind: BindingKind::NamedImport,
                is_explicit_pub_use: true,
            },
            Binding {
                from_module: agent_config_mod,
                visible_name: "LocalCfg".into(),
                namespace: Namespace::Type,
                target: local_cfg,
                visibility: BindingVisibility::Public,
                kind: BindingKind::Declared,
                is_explicit_pub_use: false,
            },
        ],
        usages: Vec::new(),
        contains: vec![
            (ws_id, agent_crate),
            (agent_crate, agent_root),
            (agent_root, agent_config_mod),
            (agent_config_mod, local_cfg),
            (ws_id, config_crate),
            (config_crate, config_root),
        ],
        signatures: Vec::new(),
        statics: Vec::new(),
        trait_implementation_sets: Vec::new(),
        semantic_facts: Default::default(),
    };

    let data_dir = tempfile::tempdir().expect("data tempdir");
    let store = test_graph_store(data_dir.path(), ws_root.path()).expect("store");
    let fp = compute_fingerprint(&store.workspace()).expect("fp");
    persist_complete_synthetic_model(&store, &fp, &model).expect("persist");
    let snap = open_current(&store).expect("open").expect("snapshot");

    // `goto` on `agent` root keeps `agent::config` as an import neighbor and hides prelude `config`.
    let nav = Navigator::new(&snap);
    let view = nav
        .goto_target(NavigationTarget::QualifiedName("agent".into()))
        .expect("goto agent");
    let imports: Vec<&str> = view
        .neighbors()
        .iter()
        .filter(|slot| slot.kind() == NeighborKind::Import)
        .map(|slot| slot.label())
        .collect();
    assert!(
        imports.contains(&"agent::config"),
        "local module `agent::config` must appear in import neighbors: {imports:?}"
    );
    assert!(
        !imports.contains(&"config"),
        "extern-crate prelude `config` must stay hidden: {imports:?}"
    );

    // `follow_trail(dependencies)` resolves `agent::config` to `Location::Module`, not `Workspace`.
    let deps_view = nav
        .follow_hyperedge(&view, TrailKind::Dependencies)
        .expect("dependencies trail");
    let dep = deps_view
        .trail()
        .iter()
        .find(|slot| slot.label() == "agent::config")
        .expect("agent::config dependency row");
    assert_eq!(
        dep.loc(),
        &Location::Module(agent_config_mod),
        "dependency row must point to the local module, not Workspace: {dep:?}"
    );

    // Direct `goto` on `"agent::config"` also resolves to the local module (03/I-2 Frontend half).
    let direct_view = nav
        .goto_target(NavigationTarget::QualifiedName("agent::config".into()))
        .expect("goto agent::config");
    assert_eq!(direct_view.focus(), &Location::Module(agent_config_mod));
}

#[test]
fn fallback_trait_implementor_rows_point_at_impl_header_line() {
    use crate::Navigator;
    use rmc_graph_build::WorkspaceFixture;
    use std::collections::BTreeMap;

    let source = concat!(
        "#[unproved_attribute]\n",                                        // line 1
        "pub struct Quarantined;\n",                                      // line 2
        "\n",                                                             // line 3
        "pub trait Tool {\n",                                             // line 4
        "    fn def(&self) -> &'static str;\n",                           // line 5
        "}\n",                                                            // line 6
        "\n",                                                             // line 7
        "pub struct Simple;\n",                                           // line 8
        "// impl Fake for Comment {\n",                                   // line 9
        "const NOTE: &str = r#\"impl Fake for Raw { fn def() {} }\"#;\n", // line 10
        "#[allow(dead_code)]\n",                                          // line 11
        "impl Tool for Simple {\n",                                       // line 12
        "    fn def(&self) -> &'static str { \"simple\" }\n",             // line 13
        "}\n",                                                            // line 14
        "\n",                                                             // line 15
        "pub struct SubagentTool<S>(S);\n",                               // line 16
        "impl<S> Tool for SubagentTool<S>\n",                             // line 17
        "where\n",                                                        // line 18
        "    S: Send + Sync + 'static,\n",                                // line 19
        "{\n",                                                            // line 20
        "    fn def(&self) -> &'static str { \"subagent\" }\n",           // line 21
        "}\n",                                                            // line 22
    );
    let fixture = WorkspaceFixture::new(
        "fallback-trait-impl-header-span",
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"tools\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("src/lib.rs", source),
        ],
    )
    .expect("create fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");

    let offset_of = |needle: &str| source.find(needle).expect("needle") as u32;
    let simple_impl_start = offset_of("impl Tool for Simple {");
    let simple_fn_start = offset_of("fn def(&self) -> &'static str { \"simple\" }");
    let subagent_impl_start = offset_of("impl<S> Tool for SubagentTool<S>");
    let subagent_fn_start = offset_of("fn def(&self) -> &'static str { \"subagent\" }");

    // Exercise the source-prefix fallback scanner directly on both single-line and multi-line impls.
    assert_eq!(
        enclosing_impl_keyword_offset(&source[..simple_fn_start as usize]),
        Some(simple_impl_start),
        "fallback scanner must find `impl Tool for Simple` line past comment, raw string, and attr"
    );
    assert_eq!(
        enclosing_impl_keyword_offset(&source[..subagent_fn_start as usize]),
        Some(subagent_impl_start),
        "fallback scanner must find multi-line where-clause `impl<S> Tool` line"
    );

    let nav = Navigator::new(&snap);
    let view = nav
        .goto_target(NavigationTarget::QualifiedName("tools::Tool".into()))
        .expect("goto tools::Tool");
    let impls: BTreeMap<&str, u32> = view
        .neighbors()
        .iter()
        .filter(|slot| slot.kind() == NeighborKind::Implementor)
        .map(|slot| match slot.loc() {
            Location::File {
                span: Some(span), ..
            } => (slot.label(), span.start()),
            other => panic!("expected File span for implementor, got {other:?}"),
        })
        .collect();

    assert_eq!(
        impls.get("tools::<Simple as tools::Tool>").copied(),
        Some(simple_impl_start),
        "single-line impl row must point at the `impl Tool for Simple` line, not `fn def`: {impls:?}"
    );
    assert_eq!(
        impls
            .get("tools::<SubagentTool<S> as tools::Tool>")
            .copied(),
        Some(subagent_impl_start),
        "multi-line where-clause impl row must point at the `impl<S> Tool` line, not `fn def`: {impls:?}"
    );
}

#[test]
fn type_neighbors_include_proven_trait_impl_members_without_name_collision() {
    use rmc_graph_build::WorkspaceFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['demo']\nresolver = '2'\n",
        ),
        (
            "demo/Cargo.toml",
            "[package]\nname = 'demo'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "demo/src/lib.rs",
            r#"pub trait Greet {
    fn hello(&self) -> &'static str;
}

pub mod a {
    #[derive(Debug, Clone)]
    pub struct Widget {
        pub value: u32,
    }

    impl Widget {
        pub fn inherent_method(&self) -> u32 {
            self.value
        }
    }
}

pub mod b {
    pub struct Widget;

    impl crate::Greet for crate::a::Widget {
        fn hello(&self) -> &'static str {
            "a"
        }
    }
}
"#,
        ),
    ];

    let fixture = WorkspaceFixture::new("view-trait-impl-collision", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let nav = crate::Navigator::new(&snap);

    // 1. `a::Widget` has its inherent `Child` method AND proven `TraitImplMember` `b::<Widget as Greet>::hello`
    //    (sorted ahead of derived `__rmc_expansion/` trait impl members).
    let a_view = nav
        .goto_target(NavigationTarget::QualifiedName("demo::a::Widget".into()))
        .expect("goto a::Widget");
    let a_children: Vec<&str> = a_view
        .neighbors()
        .iter()
        .filter(|slot| slot.kind() == NeighborKind::Child)
        .map(|slot| slot.label())
        .collect();
    assert!(
        a_children.contains(&"demo::a::Widget::inherent_method"),
        "inherent child must remain in Child bucket: {a_children:?}"
    );
    let a_trait_members: Vec<&str> = a_view
        .neighbors()
        .iter()
        .filter(|slot| slot.kind() == NeighborKind::TraitImplMember)
        .map(|slot| slot.label())
        .collect();
    let hello_pos = a_trait_members
        .iter()
        .position(|name| name.ends_with("::hello"))
        .unwrap_or_else(|| {
            panic!("a::Widget must receive proven TraitImplMember hello: {a_trait_members:?}")
        });
    assert_eq!(
        hello_pos, 0,
        "hand-written TraitImplMember must sort ahead of macro-derived members: {a_trait_members:?}"
    );

    // 2. `b::Widget` must NOT inherit `impl Greet for crate::a::Widget`!
    let b_view = nav
        .goto_target(NavigationTarget::QualifiedName("demo::b::Widget".into()))
        .expect("goto b::Widget");
    let b_trait_members: Vec<&str> = b_view
        .neighbors()
        .iter()
        .filter(|slot| slot.kind() == NeighborKind::TraitImplMember)
        .map(|slot| slot.label())
        .collect();
    assert!(
        b_trait_members.is_empty(),
        "b::Widget must NOT receive impl Greet for crate::a::Widget: {b_trait_members:?}"
    );

    // 3. `zoom_out` from `b::<Widget as Greet>::hello` lands on `demo::a::Widget` (NOT `demo::b::Widget`).
    let hello_name = a_trait_members[hello_pos];
    let hello_view = nav
        .goto_target(NavigationTarget::QualifiedName(hello_name.to_string()))
        .expect("goto hello");
    let zoomed = nav.zoom_out(&hello_view).expect("zoom_out from hello");
    assert_eq!(
        zoomed.focal_node().map(|n| n.qualified_name()),
        Some("demo::a::Widget"),
        "zoom_out from impl Greet for crate::a::Widget must reach demo::a::Widget"
    );
}
