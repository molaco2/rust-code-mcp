use super::*;
use rmc_graph_model::{Node, NodeId, NodeKind};

fn make_node(
    kind: ItemKind,
    visibility: Option<&str>,
    qualified_name: &str,
    attributes: Vec<&str>,
) -> Node {
    Node {
        id: NodeId::from_raw_bytes([0u8; 32]),
        kind: NodeKind::Item,
        display_name: qualified_name
            .rsplit("::")
            .next()
            .unwrap_or(qualified_name)
            .to_string(),
        qualified_name: qualified_name.to_string(),
        crate_id: None,
        parent_id: None,
        item_kind: Some(kind),
        file: None,
        span: None,
        module_source_file: None,
        module_child_dir: None,
        visibility: visibility.map(|s| s.to_string()),
        attributes: attributes.into_iter().map(|s| s.to_string()).collect(),
        crate_target_kind: None,
    }
}

fn s(v: &[&str]) -> HashSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn extract_derives_parses_paths_whitespace_and_ignores_other_attrs() {
    let cases: &[(&[&str], &[&str])] = &[
        (&["#[derive(Debug)]"], &["Debug"]),
        (
            &["#[derive(Debug, Clone, PartialEq)]"],
            &["Debug", "Clone", "PartialEq"],
        ),
        (&["#[derive(serde::Serialize)]"], &["Serialize"]),
        (&["#[derive(::std::fmt::Debug)]"], &["Debug"]),
        (&["#[derive(  Debug ,  Clone  )]"], &["Debug", "Clone"]),
        (
            &["#[derive(Debug)]", "#[derive(Clone)]"],
            &["Debug", "Clone"],
        ),
        (&["#[must_use]"], &[]),
        (&["///doc"], &[]),
    ];
    for (attrs, expected) in cases {
        let input: Vec<String> = attrs.iter().map(|a| (*a).to_string()).collect();
        assert_eq!(extract_derives(&input), s(expected), "{attrs:?}");
    }
}

#[test]
fn predicate_flags_pub_struct_missing_clone() {
    let node = make_node(
        ItemKind::Struct,
        Some("pub"),
        "krate::Foo",
        vec!["#[derive(Debug)]"],
    );
    let kinds = default_kind_filter();
    let required = s(&["Debug", "Clone"]);
    let result = missing_required_derives(&node, &kinds, true, &required);
    let (current, missing) = result.expect("should flag");
    assert_eq!(current, s(&["Debug"]));
    assert_eq!(missing, s(&["Clone"]));
}

#[test]
fn predicate_skips_when_all_present() {
    let node = make_node(
        ItemKind::Struct,
        Some("pub"),
        "krate::Foo",
        vec!["#[derive(Debug, Clone)]"],
    );
    let kinds = default_kind_filter();
    let required = s(&["Debug", "Clone"]);
    assert!(missing_required_derives(&node, &kinds, true, &required).is_none());
}

#[test]
fn predicate_skips_non_pub_when_pub_only() {
    let node = make_node(ItemKind::Struct, Some("pub(crate)"), "krate::Foo", vec![]);
    let kinds = default_kind_filter();
    let required = s(&["Debug"]);
    assert!(missing_required_derives(&node, &kinds, true, &required).is_none());
}

#[test]
fn predicate_does_not_judge_test_code_by_name() {
    // Test code is removed in the scan, by the item's role (`rmc-graph-roles`); a name that
    // contains `::tests::` does not make an item test code.
    let node = make_node(
        ItemKind::Struct,
        Some("pub"),
        "krate::tests::Fixture",
        vec![],
    );
    let kinds = default_kind_filter();
    let required = s(&["Debug"]);
    assert!(missing_required_derives(&node, &kinds, true, &required).is_some());
}

#[test]
fn predicate_skips_kind_outside_filter() {
    let node = make_node(ItemKind::Function, Some("pub"), "krate::do_thing", vec![]);
    let kinds = default_kind_filter();
    let required = s(&["Debug"]);
    assert!(missing_required_derives(&node, &kinds, true, &required).is_none());
}

/// On-point slice 5 (defect `06 I-11`): a trait-impl member's name gives the self type and the
/// trait of a hand-written impl, each without its path and generic arguments.
#[test]
fn a_trait_impl_member_names_its_type_and_trait() {
    assert_eq!(
        trait_impl_host("coord_tools::tool::<ApiKey as fmt::Debug>::fmt"),
        Some(("ApiKey".to_string(), "Debug".to_string()))
    );
    assert_eq!(
        trait_impl_host("domain::id::<Uuid as core::convert::From<SessionId>>::from"),
        Some(("Uuid".to_string(), "From".to_string()))
    );
    assert_eq!(
        trait_impl_host("m::<Port<T> as Clone>::clone"),
        Some(("Port".to_string(), "Clone".to_string()))
    );
    assert_eq!(trait_impl_host("m::Port<T>::get"), None);
}

#[test]
fn derive_audit_emits_true_rust_visibility_and_respects_pub_only() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = 'vis_derive'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "src/lib.rs",
            "pub struct PubS;\n\
             pub(crate) struct CrateS;\n\
             mod inner {\n\
                 pub(super) struct SuperS;\n\
                 pub(in crate::inner) struct PathS;\n\
                 pub(self) struct SelfS;\n\
                 struct PrivS;\n\
             }\n",
        ),
    ];
    let fixture = rmc_graph_build::WorkspaceFixture::new("derive-vis", FILES).unwrap();
    let snap = fixture
        .publish(&fixture.declaration_graph().unwrap())
        .unwrap();
    let run = |pub_only| {
        derive_audit(
            &snap,
            DeriveAuditOpts {
                crate_id_filter: None,
                kind_filter: default_kind_filter(),
                required_derives: s(&["Debug"]),
                pub_only,
                skip_test_items: true,
                admitted: None,
            },
        )
        .unwrap()
        .into_iter()
        .map(|f| (f.qualified_name, f.visibility))
        .collect::<BTreeMap<_, _>>()
    };
    let map = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>()
    };

    assert_eq!(run(true), map(&[("vis_derive::PubS", "pub")]));
    assert_eq!(
        run(false),
        map(&[
            ("vis_derive::CrateS", "pub(crate)"),
            ("vis_derive::PubS", "pub"),
            ("vis_derive::inner::PathS", "pub(in crate::inner)"),
            ("vis_derive::inner::PrivS", "private"),
            ("vis_derive::inner::SelfS", "private"),
            ("vis_derive::inner::SuperS", "pub(super)"),
        ])
    );
}

#[test]
fn resolve_item_visibility_normalizes_and_falls_back_to_bindings() {
    let nid = |b: u8| NodeId::from_raw_bytes([b; 32]);
    let specs = [
        (1, NodeKind::Crate, "demo", None, None),
        (2, NodeKind::Module, "demo", Some(1), Some(1)),
        (3, NodeKind::Module, "demo::a", Some(1), Some(2)),
        (4, NodeKind::Module, "demo::a::b", Some(1), Some(3)),
        (5, NodeKind::Module, "demo::a::b::c", Some(1), Some(4)),
    ];
    let nodes: BTreeMap<NodeId, Node> = specs
        .into_iter()
        .map(|(b, kind, qn, crate_b, parent_b)| {
            let mut node = make_node(ItemKind::Struct, None, qn, vec![]);
            node.id = nid(b);
            node.kind = kind;
            node.item_kind = None;
            node.crate_id = crate_b.map(nid);
            node.parent_id = parent_b.map(nid);
            (nid(b), node)
        })
        .collect();
    let mut item = make_node(ItemKind::Struct, None, "demo::a::b::c::S", vec![]);
    item.crate_id = Some(nid(1));
    item.parent_id = Some(nid(5));

    use BindingVisibility::{Crate, Private, Public, RestrictedTo};
    for (vis, expected) in [
        (Some(Public), "pub"),
        (Some(Crate(nid(1))), "pub(crate)"),
        (Some(RestrictedTo(nid(5))), "private"),
        (Some(RestrictedTo(nid(4))), "pub(super)"),
        (Some(RestrictedTo(nid(2))), "pub(crate)"),
        (Some(RestrictedTo(nid(3))), "pub(in crate::a)"),
        (Some(Private), "private"),
        (None, "private"),
    ] {
        assert_eq!(resolve_item_visibility(&item, vis, &nodes), expected);
    }
    item.visibility = Some("pub ( in self )".to_owned());
    assert_eq!(resolve_item_visibility(&item, None, &nodes), "private");
}
