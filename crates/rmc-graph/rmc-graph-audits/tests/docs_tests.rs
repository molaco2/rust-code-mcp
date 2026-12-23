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

#[test]
fn detects_missing_doc_on_pub_item() {
    let node = make_node(ItemKind::Function, Some("pub"), "krate::do_thing", vec![]);
    let kinds = default_kind_filter();
    assert!(is_undocumented_pub_item(&node, &kinds));
}

#[test]
fn skips_pub_item_with_doc_comment() {
    let node = make_node(
        ItemKind::Function,
        Some("pub"),
        "krate::do_thing",
        vec!["/// Top doc.", "/// Continued."],
    );
    let kinds = default_kind_filter();
    assert!(!is_undocumented_pub_item(&node, &kinds));
}

#[test]
fn skips_non_pub_item() {
    let node = make_node(
        ItemKind::Function,
        Some("pub(crate)"),
        "krate::do_thing",
        vec![],
    );
    let kinds = default_kind_filter();
    assert!(!is_undocumented_pub_item(&node, &kinds));
}

/// On-point slice 5 (defect `06 I-4`): a method or an associated function of an inherent `impl`
/// is audited by its written `pub`; a member of a trait is not.
#[test]
fn an_inherent_method_is_audited_and_a_trait_member_is_not() {
    let host = |kind| {
        let mut node = make_node(kind, None, "krate::Host", vec![]);
        node.id = NodeId::from_raw_bytes([1u8; 32]);
        node
    };
    let mut method = make_node(ItemKind::Method, Some("pub"), "krate::Host::label", vec![]);
    method.parent_id = Some(NodeId::from_raw_bytes([1u8; 32]));
    let enum_host = BTreeMap::from([(host(ItemKind::Enum).id, host(ItemKind::Enum))]);
    assert!(is_inherent_member(&enum_host, &method));
    let trait_host = BTreeMap::from([(host(ItemKind::Trait).id, host(ItemKind::Trait))]);
    assert!(!is_inherent_member(&trait_host, &method));
    assert!(default_kind_filter().contains(&ItemKind::AssocFunction));
    let documented = make_node(
        ItemKind::Method,
        Some("pub"),
        "krate::Host::label",
        vec!["/** Block doc. */"],
    );
    assert!(!is_undocumented_pub_item(&documented, &default_kind_filter()));
}

#[test]
fn predicate_does_not_judge_test_code_by_name() {
    // Test code is removed in the scan, by the item's role (`rmc-graph-roles`); a name that
    // contains `::tests::` does not make an item test code.
    let node = make_node(
        ItemKind::Function,
        Some("pub"),
        "krate::tests::helper",
        vec![],
    );
    let kinds = default_kind_filter();
    assert!(is_undocumented_pub_item(&node, &kinds));
}
