use super::*;
use crate::test_support::{
    item_copies, item_copy_pair, item_in_file, multi_target_fixture, trait_impl_members_in_file,
};

fn collect_item_qns(tree: &ModuleTreeNode, out: &mut Vec<String>) {
    if tree.kind.starts_with("Item.") || tree.kind == "Item" {
        out.push(tree.qualified_name.clone());
    }
    for child in &tree.children {
        collect_item_qns(child, out);
    }
}

fn find_subtree<'a>(tree: &'a ModuleTreeNode, qn: &str) -> Option<&'a ModuleTreeNode> {
    if tree.qualified_name == qn {
        return Some(tree);
    }
    tree.children
        .iter()
        .find_map(|child| find_subtree(child, qn))
}

#[test]
fn same_name_lib_and_bin_targets_both_preserved_in_hierarchy() {
    let snap = &multi_target_fixture().snap;
    let roles = RoleMap::for_snapshot(snap).expect("role map");
    let lib_entry = roles.representative(item_copies(snap, "apex::lib_entry")[0]);
    let bin_main = roles.representative(item_copies(snap, "apex::main")[0]);
    let helpers: HashSet<NodeId> = item_copies(snap, "apex::shared_helper")
        .into_iter()
        .map(|id| roles.representative(id))
        .collect();
    assert_eq!(helpers.len(), 2, "apex lib and bin helpers are distinct");

    let mut retained: HashSet<NodeId> = [lib_entry, bin_main].into_iter().collect();
    retained.extend(helpers);

    let (tree, order) = project_hierarchy(snap, &roles, &retained).expect("project_hierarchy");
    assert_eq!(tree.kind, "Workspace");
    assert_eq!(tree.children.len(), 2);
    assert!(tree.children.iter().all(|c| c.qualified_name == "apex"));
    assert_eq!(order.len(), retained.len());

    let mut items = Vec::new();
    collect_item_qns(&tree, &mut items);
    items.sort();
    assert_eq!(
        items,
        vec![
            "apex::lib_entry",
            "apex::main",
            "apex::shared_helper",
            "apex::shared_helper",
        ]
    );
}

#[test]
fn cfg_test_only_item_merges_into_base_crate_representative() {
    let snap = &multi_target_fixture().snap;
    let roles = RoleMap::for_snapshot(snap).expect("role map");
    let (tick, _) = item_copy_pair(snap, &roles, "core_lib::tick");
    let test_tick = roles.representative(item_copies(snap, "core_lib::tests::test_tick")[0]);

    let retained: HashSet<NodeId> = [tick, test_tick].into_iter().collect();
    let (tree, order) = project_hierarchy(snap, &roles, &retained).expect("project_hierarchy");

    assert_eq!(tree.kind, "Crate");
    assert_eq!(tree.qualified_name, "core_lib");
    assert_eq!(order.len(), 2);

    let mut items = Vec::new();
    collect_item_qns(&tree, &mut items);
    items.sort();
    assert_eq!(items, vec!["core_lib::tests::test_tick", "core_lib::tick"]);
}

#[test]
fn non_representative_copy_and_empty_retained_project_cleanly() {
    let snap = &multi_target_fixture().snap;
    let roles = RoleMap::for_snapshot(snap).expect("role map");
    let (rep, non_rep) = item_copy_pair(snap, &roles, "core_lib::tick");

    let from_rep = project_hierarchy(snap, &roles, &HashSet::from([rep])).expect("rep tree");
    let from_copy = project_hierarchy(snap, &roles, &HashSet::from([non_rep])).expect("copy tree");
    assert_eq!(from_rep, from_copy);

    let test_only = roles.representative(item_copies(snap, "core_lib::tests::test_tick")[0]);
    let (from_test_only, order) =
        project_hierarchy(snap, &roles, &HashSet::from([test_only])).expect("test-only tree");
    assert_eq!(from_test_only.kind, "Crate");
    assert_eq!(from_test_only.qualified_name, "core_lib");
    assert_eq!(order, vec![(test_only, 3)]);

    let (empty, empty_order) = project_hierarchy(snap, &roles, &HashSet::new()).expect("empty");
    assert_eq!(empty.kind, "Workspace");
    assert!(empty.children.is_empty());
    assert!(empty_order.is_empty());
}

#[test]
fn parentless_trait_impl_members_nest_within_owning_crate() {
    let snap = &multi_target_fixture().snap;
    let roles = RoleMap::for_snapshot(snap).expect("role map");

    // 1. Same-crate `impl Drop for MovementPack` nests under `MovementPack -> core_lib`.
    let drop_members = trait_impl_members_in_file(snap, &roles, "drop", "core_lib/src/lib.rs");
    assert_eq!(drop_members.len(), 1, "expected Drop::drop in core_lib");
    let drop_id = drop_members[0];
    let (tick_id, _) = item_copy_pair(snap, &roles, "core_lib::tick");

    let (core_tree, core_order) =
        project_hierarchy(snap, &roles, &HashSet::from([tick_id, drop_id]))
            .expect("core_lib trait-impl hierarchy");
    assert_eq!(
        core_tree.kind, "Crate",
        "same-crate trait impl must stay inside single core_lib crate"
    );
    assert_eq!(core_tree.qualified_name, "core_lib");
    let mp = find_subtree(&core_tree, "core_lib::MovementPack")
        .expect("Drop::drop must attach under MovementPack");
    assert!(
        mp.children.iter().any(|c| c.display_name == "drop"),
        "MovementPack children should hold drop: {mp:?}"
    );
    assert_eq!(core_order, vec![(drop_id, 3), (tick_id, 2)]);

    // 2. Cross-crate (`impl LocalTag for core_lib::MovementPack`) and primitive
    // (`impl LocalTag for u32`) impls in `apex` stay inside `apex` (never jump to `core_lib`).
    let tag_members = trait_impl_members_in_file(snap, &roles, "tag", "apex/src/lib.rs");
    assert_eq!(tag_members.len(), 2, "expected two LocalTag::tag impls");
    let (apex_tree, apex_order) =
        project_hierarchy(snap, &roles, &tag_members.iter().copied().collect())
            .expect("apex trait-impl hierarchy");
    assert_eq!(apex_tree.kind, "Crate");
    assert_eq!(apex_tree.qualified_name, "apex");
    assert_eq!(apex_order.len(), 2);
}

#[test]
fn outline_order_tracks_exact_retained_ids_across_same_name_targets() {
    let snap = &multi_target_fixture().snap;
    let roles = RoleMap::for_snapshot(snap).expect("role map");
    let lib_step = item_in_file(snap, &roles, "apex::Runner::Step", "apex/src/lib.rs");
    let bin_runner = item_in_file(snap, &roles, "apex::Runner", "apex/src/main.rs");

    let (tree, order) = project_hierarchy(snap, &roles, &HashSet::from([lib_step, bin_runner]))
        .expect("project_hierarchy");
    assert_eq!(tree.kind, "Workspace");
    assert_eq!(tree.children.len(), 2);
    // `apex` lib sorts before `apex` bin; unretained `Runner` in lib must not appear in `order`.
    assert_eq!(order, vec![(lib_step, 4), (bin_runner, 3)]);
}

#[test]
fn prune_linked_roots_drops_attached_roots_and_keeps_one_cycle_rep() {
    let (root, mid, cyc_a, cyc_b) = (
        NodeId::from_raw_bytes([0x01; 32]),
        NodeId::from_raw_bytes([0x02; 32]),
        NodeId::from_raw_bytes([0x10; 32]),
        NodeId::from_raw_bytes([0x20; 32]),
    );
    let children = HashMap::from([
        (root, HashSet::from([mid])),
        (cyc_a, HashSet::from([cyc_b])),
        (cyc_b, HashSet::from([cyc_a])),
    ]);
    let pruned = prune_linked_roots(&HashSet::from([root, mid, cyc_a, cyc_b]), &children);
    assert_eq!(pruned, HashSet::from([root, cyc_a]));
}
