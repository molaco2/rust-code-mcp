use super::*;
use crate::Navigator;
use crate::test_support::{fixture, id};

#[test]
fn graph_view_queries_preserve_typed_transaction_results() {
    let fixture = fixture();
    let missing_id = id(99);
    let txn = fixture.snap.read_txn().expect("typed read transaction");
    let caller = txn
        .node(fixture.caller_id)
        .expect("caller lookup")
        .expect("caller node");
    assert_eq!(caller.id, fixture.caller_id);
    let module_id = caller.parent_id.expect("caller module");
    let mut children = txn
        .children(module_id)
        .expect("module children")
        .collect::<Result<Vec<_>, _>>()
        .expect("decode module children");
    children.sort();
    assert_eq!(children, vec![fixture.caller_id, fixture.callee_id]);
    assert_eq!(txn.node(missing_id).expect("typed missing lookup"), None);
    drop(txn);

    let view = Navigator::new(&fixture.snap)
        .with_budget(20_000)
        .goto(Location::Module(module_id))
        .expect("module view");
    let child_labels = view
        .neighbors()
        .iter()
        .filter(|slot| slot.kind() == crate::NeighborKind::Child)
        .map(|slot| slot.label())
        .collect::<Vec<_>>();
    assert_eq!(child_labels, vec!["fixture::callee", "fixture::caller"]);
    assert_eq!(
        Location::Item(fixture.callee_id)
            .parent(&fixture.snap)
            .expect("typed parent lookup"),
        Some(Location::Module(module_id))
    );
}

#[test]
fn a_node_id_target_names_the_node_by_its_full_id_or_a_unique_prefix() {
    let fixture = fixture();
    let hex = fixture.callee_id.to_hex();

    for text in [
        hex.clone(),
        hex[..8].to_string(),
        hex[..12].to_ascii_uppercase(),
    ] {
        assert_eq!(
            NavigationTarget::NodeId(text.clone())
                .resolve(&fixture.snap)
                .unwrap_or_else(|error| panic!("{text}: {error}")),
            Location::Item(fixture.callee_id),
            "{text}"
        );
    }
    let module_hex = id(3).to_hex();
    assert_eq!(
        NavigationTarget::NodeId(module_hex[..8].to_string())
            .resolve(&fixture.snap)
            .unwrap(),
        Location::Module(id(3))
    );
}

#[test]
fn an_ambiguous_node_id_prefix_is_an_error_with_the_candidates() {
    use rmc_graph_query::resolve::NodeIdTargetError;
    let fixture = crate::test_support::fixture_with_caller_twin();
    let prefix = fixture.caller_id.to_hex()[..8].to_string();
    assert!(crate::test_support::twin_id().to_hex().starts_with(&prefix));

    let error = NavigationTarget::NodeId(prefix.clone())
        .resolve(&fixture.snap)
        .unwrap_err();
    let ViewError::NodeIdTarget(NodeIdTargetError::Ambiguous { candidates, .. }) = &error else {
        panic!("expected an ambiguous node id, got {error:?}");
    };
    let names = candidates
        .iter()
        .map(|candidate| candidate.qualified_name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["fixture::caller", "fixture::twin"]);
    assert!(candidates.iter().all(|candidate| candidate.line == Some(1)));
    let text = error.to_string();
    assert!(text.contains("matches more than one node"), "{text}");
    assert!(text.contains("`fixture::caller` id 040404040"), "{text}");
    assert!(text.contains("src/lib.rs:1"), "{text}");

    let unique = NavigationTarget::NodeId(fixture.caller_id.to_hex()[..9].to_string())
        .resolve(&fixture.snap)
        .unwrap();
    assert_eq!(
        unique,
        Location::Item(fixture.caller_id),
        "one more digit is unique"
    );
}

#[test]
fn an_unknown_or_short_node_id_target_is_an_error() {
    use rmc_graph_query::resolve::NodeIdTargetError;
    let fixture = fixture();

    let error = NavigationTarget::NodeId("abcdef01".to_string())
        .resolve(&fixture.snap)
        .unwrap_err();
    assert!(
        matches!(&error, ViewError::NodeIdTarget(NodeIdTargetError::Unknown { prefix }) if prefix == "abcdef01"),
        "{error:?}"
    );

    let error = NavigationTarget::NodeId("0505050".to_string())
        .resolve(&fixture.snap)
        .unwrap_err();
    assert!(
        matches!(
            &error,
            ViewError::NodeIdTarget(NodeIdTargetError::Invalid { .. })
        ),
        "{error:?}"
    );
    assert!(
        error.to_string().contains("at least 8 hex digits"),
        "{error}"
    );
}

#[test]
fn codemap_and_navigation_agree_on_equal_span_different_qualified_name_declarations() {
    use rmc_graph_build::WorkspaceFixture;
    use rmc_graph_query::resolve::enclosing_item_for_byte_range;

    const SHARED: &str = "\
pub fn f1() -> u32 { 1 }
pub fn f2() -> u32 { 2 }
pub fn f3() -> u32 { 3 }
pub fn f4() -> u32 { 4 }
pub fn f5() -> u32 { 5 }
pub fn f6() -> u32 { 6 }
pub fn f7() -> u32 { 7 }
pub fn f8() -> u32 { 8 }
pub fn f9() -> u32 { 9 }
pub fn f10() -> u32 { 10 }
pub fn f11() -> u32 { 11 }
pub fn f12() -> u32 { 12 }
";

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = 'dualmount'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "src/lib.rs",
            "#[path = \"shared.rs\"]\npub mod production;\n\n#[cfg(test)]\n#[path = \"shared.rs\"]\nmod mock;\n",
        ),
        ("src/shared.rs", SHARED),
    ];

    let fixture = WorkspaceFixture::new("view-equal-span-agreement", FILES).expect("write fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build declaration graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let line_ranges = snap
        .line_text_ranges("src/shared.rs")
        .expect("line text ranges for src/shared.rs");
    let txn = snap.read_txn().expect("read txn");

    for index in 1..=12u32 {
        let prod_name = format!("dualmount::production::f{index}");
        let mock_name = format!("dualmount::mock::f{index}");

        let prod_nodes = snap
            .lookup_all_by_qualified_name(&prod_name)
            .expect("lookup production fn");
        let mock_nodes = snap
            .lookup_all_by_qualified_name(&mock_name)
            .expect("lookup mock fn");
        assert!(
            !prod_nodes.is_empty(),
            "expected production item {prod_name} in snapshot"
        );
        assert!(
            !mock_nodes.is_empty(),
            "expected mock item {mock_name} in snapshot"
        );
        assert_eq!(
            prod_nodes[0].1.span, mock_nodes[0].1.span,
            "production and mock copies of f{index} must share the exact same span"
        );

        let (start, end) = line_ranges[(index - 1) as usize];
        let codemap_id = enclosing_item_for_byte_range(&snap, "src/shared.rs", start, end)
            .unwrap_or_else(|| panic!("codemap resolution missing for f{index}"));
        let nav_by_span = Location::from_file_span(&snap, "src/shared.rs", Span::new(start, end))
            .unwrap_or_else(|error| {
                panic!("navigation span resolution failed for f{index}: {error}")
            });
        let nav_by_lines = NavigationTarget::FileLines {
            file: "src/shared.rs".to_string(),
            line_start: index,
            line_end: index,
            span: None,
        }
        .resolve(&snap)
        .unwrap_or_else(|error| panic!("navigation lines resolution failed for f{index}: {error}"));

        assert_eq!(
            nav_by_span,
            Location::Item(codemap_id),
            "Location::from_file_span must agree with enclosing_item_for_byte_range on f{index}"
        );
        assert_eq!(
            nav_by_lines,
            Location::Item(codemap_id),
            "NavigationTarget::FileLines must agree with enclosing_item_for_byte_range on f{index}"
        );

        let resolved_node = txn
            .node(codemap_id)
            .expect("read resolved node")
            .expect("resolved node exists");
        assert_eq!(
            resolved_node.qualified_name, prod_name,
            "equal-span different-name declarations must select production::{index}, never mock::"
        );
    }
}
