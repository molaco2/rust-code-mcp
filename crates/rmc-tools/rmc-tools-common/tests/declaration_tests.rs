use super::*;

#[test]
fn a_header_keeps_generics_lifetimes_receiver_and_where() {
    let source = "/// Docs.\n#[inline]\npub fn check_with<'a, F>(\n    &'a self,\n    check: F, // the test\n) -> Option<&'a P>\nwhere\n    F: Fn(&P) -> bool + 'static,\n{\n    None\n}\n";
    assert_eq!(
        declaration_header(source, Some(ItemKind::Method)).as_deref(),
        Some(
            "pub fn check_with<'a, F>(&'a self, check: F) -> Option<&'a P> where F: Fn(&P) -> bool + 'static"
        )
    );
}

#[test]
fn a_trait_method_without_body_ends_at_its_semicolon() {
    let source = "fn execute<'a>(&'a self, args: ToolArguments, cancel: &'a CancelToken) -> ToolFuture<'a>;\n";
    assert_eq!(
        declaration_header(source, Some(ItemKind::Method)).as_deref(),
        Some(
            "fn execute<'a>(&'a self, args: ToolArguments, cancel: &'a CancelToken) -> ToolFuture<'a>"
        )
    );
}

#[test]
fn a_non_function_has_a_header_too() {
    assert_eq!(
        declaration_header("pub const LIMIT: usize = 4;", Some(ItemKind::Const)).as_deref(),
        Some("pub const LIMIT: usize")
    );
    assert_eq!(
        declaration_header(
            "pub trait Tool: Send + Sync {\n    fn x(&self);\n}",
            Some(ItemKind::Trait)
        )
        .as_deref(),
        Some("pub trait Tool: Send + Sync")
    );
    assert_eq!(
        declaration_header(
            "#[derive(Debug)]\npub struct Name(String);",
            Some(ItemKind::Struct)
        )
        .as_deref(),
        Some("pub struct Name(String)")
    );
    assert_eq!(
        declaration_header(
            "pub type Map<K> = std::collections::HashMap<K, u8>;",
            Some(ItemKind::TypeAlias)
        )
        .as_deref(),
        Some("pub type Map<K> = std::collections::HashMap<K, u8>")
    );
}

#[test]
fn the_graph_form_keeps_visibility_name_generics_and_receiver() {
    let node = Node {
        id: rmc_graph_model::NodeId::from_raw_bytes([1; 32]),
        kind: NodeKind::Item,
        display_name: "compute".to_owned(),
        qualified_name: "demo::compute".to_owned(),
        crate_id: None,
        parent_id: None,
        item_kind: Some(ItemKind::Method),
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: Some("pub".to_owned()),
        attributes: Vec::new(),
        crate_target_kind: None,
    };
    let signature = FunctionSignature {
        is_async: true,
        self_param: Some(SelfKind::Ref),
        params: vec![Param {
            name: "value".to_owned(),
            ty: "u32".to_owned(),
            by_ref: false,
            mutability: false,
        }],
        return_type: "bool".to_owned(),
        generics: vec![GenericBound {
            name: "T".to_owned(),
            bounds: vec!["Send".to_owned()],
        }],
    };
    assert_eq!(
        render_function_signature(&node, &signature),
        "pub async fn compute<T: Send>(&self, value: u32) -> bool"
    );
    let mut renderer = DeclarationRenderer::graph_only();
    assert_eq!(
        renderer.signature(&node, Some(&signature)).as_deref(),
        Some("pub async fn compute<T: Send>(&self, value: u32) -> bool")
    );
    let mut private = node.clone();
    private.visibility = None;
    assert_eq!(renderer.visibility(&private).as_deref(), Some("private"));
    private.qualified_name = "demo::<Thing as Clone>::clone".to_owned();
    assert_eq!(renderer.visibility(&private).as_deref(), Some("inherited"));
}

fn test_node(id: u8, kind: NodeKind, qualified_name: &str, visibility: Option<&str>) -> Node {
    Node {
        id: rmc_graph_model::NodeId::from_raw_bytes([id; 32]),
        kind,
        display_name: qualified_name
            .rsplit("::")
            .next()
            .unwrap_or(qualified_name)
            .to_owned(),
        qualified_name: qualified_name.to_owned(),
        crate_id: None,
        parent_id: None,
        item_kind: None,
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: visibility.map(str::to_owned),
        attributes: Vec::new(),
        crate_target_kind: None,
    }
}

#[test]
fn enum_impl_private_methods_do_not_inherit_enum_visibility() {
    let make_node =
        |id: u8, item_kind: ItemKind, qualified_name: &str, visibility: Option<&str>| {
            let mut node = test_node(id, NodeKind::Item, qualified_name, visibility);
            node.item_kind = Some(item_kind);
            node
        };

    let pub_enum = make_node(1, ItemKind::Enum, "demo::Mode", Some("pub"));
    let pub_crate_enum = make_node(2, ItemKind::Enum, "demo::InnerMode", Some("pub(crate)"));
    let pub_trait = make_node(3, ItemKind::Trait, "demo::Tool", Some("pub"));

    // Enum variants still inherit the enum's visibility.
    let variant = make_node(4, ItemKind::EnumVariant, "demo::Mode::Interactive", None);
    assert_eq!(
        visibility_with_parent(&variant, Some(&pub_enum)).as_deref(),
        Some("pub")
    );
    let crate_variant = make_node(5, ItemKind::EnumVariant, "demo::InnerMode::Batch", None);
    assert_eq!(
        visibility_with_parent(&crate_variant, Some(&pub_crate_enum)).as_deref(),
        Some("pub(crate)")
    );

    // Private inherent methods on a pub or pub(crate) enum stay private (review 01/I-1).
    let private_method = make_node(6, ItemKind::Method, "demo::Mode::session_id", None);
    assert_eq!(
        visibility_with_parent(&private_method, Some(&pub_enum)).as_deref(),
        Some("private")
    );
    let private_crate_method = make_node(7, ItemKind::Method, "demo::InnerMode::helper", None);
    assert_eq!(
        visibility_with_parent(&private_crate_method, Some(&pub_crate_enum)).as_deref(),
        Some("private")
    );

    // Explicitly public inherent methods on an enum keep their written visibility.
    let pub_method = make_node(8, ItemKind::Method, "demo::Mode::open", Some("pub"));
    assert_eq!(
        visibility_with_parent(&pub_method, Some(&pub_enum)).as_deref(),
        Some("pub")
    );

    // Trait definition items inherit their trait's normalized visibility.
    let trait_method = make_node(9, ItemKind::Method, "demo::Tool::def", None);
    let self_enum = make_node(15, ItemKind::Enum, "demo::LocalEnum", Some("pub(self)"));
    let self_variant = make_node(16, ItemKind::EnumVariant, "demo::LocalEnum::A", None);
    let self_trait = make_node(
        17,
        ItemKind::Trait,
        "demo::LocalTrait",
        Some("pub(in self)"),
    );
    let self_trait_fn = make_node(18, ItemKind::Method, "demo::LocalTrait::f", None);
    for (item, parent, expected) in [
        (&trait_method, &pub_trait, "pub"),
        (&self_variant, &self_enum, "private"),
        (&self_trait_fn, &self_trait, "private"),
    ] {
        assert_eq!(
            visibility_with_parent(item, Some(parent)).as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn issue_22_module_visibility_distinguishes_child_modules_and_crate_roots() {
    let crate_node = test_node(10, NodeKind::Crate, "demo", None);
    let make_mod = |id: u8, name: &str, parent: rmc_graph_model::NodeId, vis: Option<&str>| {
        let mut node = test_node(id, NodeKind::Module, name, vis);
        node.crate_id = Some(crate_node.id);
        node.parent_id = Some(parent);
        node
    };
    let root_pub = make_mod(11, "demo", crate_node.id, Some("pub"));
    let root_none = make_mod(11, "demo", crate_node.id, None);
    let child_priv = make_mod(12, "demo::hidden", root_pub.id, None);
    let child_pub = make_mod(13, "demo::api", root_pub.id, Some("pub"));
    let child_self = make_mod(14, "demo::self_mod", root_pub.id, Some("pub(self)"));

    let mut renderer = DeclarationRenderer::graph_only();
    let cases = [
        (&child_priv, Some(&root_pub), Some("private"), "mod hidden"),
        (&child_pub, Some(&root_pub), Some("pub"), "pub mod api"),
        (
            &child_self,
            Some(&root_pub),
            Some("private"),
            "mod self_mod",
        ),
        (&root_pub, Some(&crate_node), Some("pub"), "pub mod demo"),
        (&root_none, Some(&crate_node), None, "mod demo"),
        (&root_none, None, None, "mod demo"),
    ];
    for (node, parent, expected_vis, expected_sig) in cases {
        assert_eq!(
            visibility_with_parent(node, parent).as_deref(),
            expected_vis
        );
        assert_eq!(
            renderer.signature(node, None).as_deref(),
            Some(expected_sig)
        );
    }
    assert_eq!(visibility_with_parent(&crate_node, None), None);

    // Canonical normalizer handles all valid Rust restricted spellings.
    for (raw, expected) in [
        (Some("pub(self)"), Some("private")),
        (Some("pub(in self)"), Some("private")),
        (Some("pub( self )"), Some("private")),
        (Some("pub (self)"), Some("private")),
        (Some("pub(\n  in\n  self\n)"), Some("private")),
        (Some(" pub ( crate ) "), Some("pub(crate)")),
        (Some("pub ( super )"), Some("pub(super)")),
        (Some("pub( in crate :: foo )"), Some("pub(in crate::foo)")),
        (Some("  "), None),
        (None, None),
    ] {
        assert_eq!(
            normalize_written_visibility(raw).as_deref(),
            expected,
            "raw={raw:?}"
        );
    }
}
