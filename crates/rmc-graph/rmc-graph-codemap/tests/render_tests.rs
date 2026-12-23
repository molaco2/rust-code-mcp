use super::*;

use crate::model::CodemapOptions;
use crate::test_support::{
    hand_built_codemap, hand_built_same_qn_mod_and_fn, item_in_file, multi_target_fixture,
    shared_fixture, trait_impl_members_in_file,
};

#[test]
fn render_mermaid_against_hand_built() {
    let m = render_mermaid(&hand_built_codemap());
    assert!(m.starts_with("flowchart LR\n"), "got:\n{m}");
    for expected in [
        "\"mod demo_crate\"",
        "[\"caller\"]:::seed",
        "[\"callee\"]\n",
        "-->|calls|",
        "classDef seed fill:#fde68a",
    ] {
        assert!(m.contains(expected), "missing `{expected}` in:\n{m}");
    }
}

#[test]
fn render_outline_against_hand_built() {
    let cm = hand_built_codemap();
    let o = render_outline(&cm);

    // Sorted by qualified name: callee (non-seed) appears first.
    let mut lines = o.lines();
    let callee_line = lines.next().expect("at least one outline line");
    let caller_line = lines.next().expect("at least two outline lines");

    // Non-seed line: two-space indent (depth=1, one `::`) plus
    // the qualified name, kind, and file:line tail.
    assert!(
        callee_line.contains("demo_crate::callee  [Function]  src/lib.rs:1"),
        "expected callee outline line, got: {callee_line}"
    );
    // Seed line: "* " replaces the last two indent spaces.
    assert!(
        caller_line.starts_with("* demo_crate::caller"),
        "expected seed marker on caller line, got: {caller_line}"
    );
    assert!(
        caller_line.contains("[Function]") && caller_line.contains("src/lib.rs:1"),
        "expected kind+location on caller line, got: {caller_line}"
    );
}

async fn shared_caller_codemap() -> Codemap {
    let names = vec!["synthetic_codemap_crate::caller".to_string()];
    crate::build_codemap(
        &shared_fixture().snap,
        None,
        Some(&names),
        None,
        &CodemapOptions::default(),
        &[],
    )
    .await
    .expect("build_codemap smoke fixture")
}

async fn depth0_multi_target(seeds: &[(NodeId, f32)]) -> Codemap {
    let opts = CodemapOptions {
        max_nodes: 10,
        depth: 0,
        ..CodemapOptions::default()
    };
    crate::build_codemap(
        &multi_target_fixture().snap,
        None,
        None,
        Some(seeds),
        &opts,
        &[],
    )
    .await
    .expect("build_codemap depth-0 multi-target")
}

#[tokio::test]
async fn render_mermaid_smoke() {
    let m = render_mermaid(&shared_caller_codemap().await);
    assert!(m.starts_with("flowchart LR\n"));
    assert!(m.contains(":::seed"));
    assert!(m.contains("classDef seed"));
    assert!(m.contains("\"mod synthetic_codemap_crate\""));
}

#[tokio::test]
async fn render_outline_smoke() {
    let o = render_outline(&shared_caller_codemap().await);
    assert!(
        o.lines()
            .any(|l| l.contains("* synthetic_codemap_crate::caller")),
        "expected seed marker in outline output, got:\n{o}"
    );
}

#[tokio::test]
async fn render_parity_across_json_mermaid_and_outline_for_multi_target_workspace() {
    let snap = &multi_target_fixture().snap;
    let names = vec!["core_lib::tick".to_string()];
    let opts = CodemapOptions {
        max_nodes: 25,
        depth: 2,
        max_incoming_per_node: 8,
        include_tests: true,
        ..CodemapOptions::default()
    };
    let cm = crate::build_codemap(snap, None, Some(&names), None, &opts, &[])
        .await
        .expect("build_codemap succeeds on multi-target fixture");

    let helper_files: Vec<&str> = cm
        .nodes
        .iter()
        .filter(|n| n.qualified_name == "apex::shared_helper")
        .filter_map(|n| n.file.as_deref())
        .collect();
    assert_eq!(helper_files, vec!["apex/src/lib.rs", "apex/src/main.rs"]);
    assert!(
        cm.nodes
            .iter()
            .any(|n| n.qualified_name == "core_lib::tests::test_tick")
    );

    let mermaid = render_mermaid(&cm);
    let mermaid_nodes = mermaid
        .lines()
        .filter(|l| l.trim_start().starts_with("n_") && l.contains("[\""))
        .count();
    let outline = render_outline(&cm);
    let lines: Vec<&str> = outline.lines().collect();
    assert_eq!(mermaid_nodes, cm.nodes.len(), "mermaid:\n{mermaid}");
    assert_eq!(lines.len(), cm.nodes.len(), "outline:\n{outline}");

    let idx = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("missing `{needle}` in outline:\n{outline}"))
    };
    // Subtree placement: lib's helper sits with `lib_entry` before `main`;
    // bin's helper sits after `main`.
    let lib_helper = idx("apex::shared_helper  [Function]  apex/src/lib.rs:");
    let bin_helper = idx("apex::shared_helper  [Function]  apex/src/main.rs:");
    assert!(idx("apex::lib_entry") < lib_helper && lib_helper < idx("apex::main"));
    assert!(idx("apex::main") < bin_helper);
    assert!(outline.contains("core_lib::tests::test_tick  [Function]"));
}

#[tokio::test]
async fn render_outline_nests_trait_impl_and_never_hijacks_unretained_ancestor() {
    let snap = &multi_target_fixture().snap;
    let roles = rmc_graph_roles::RoleMap::for_snapshot(snap).expect("role map");

    // `impl Drop for MovementPack` nests deeper than `MovementPack` in one crate.
    let mp = item_in_file(
        snap,
        &roles,
        "core_lib::MovementPack",
        "core_lib/src/lib.rs",
    );
    let drop_id = trait_impl_members_in_file(snap, &roles, "drop", "core_lib/src/lib.rs")[0];
    let drop_cm = depth0_multi_target(&[(mp, 2.0), (drop_id, 1.0)]).await;
    assert_eq!(drop_cm.hierarchy.kind, "Crate");
    let drop_out = render_outline(&drop_cm);
    let drop_lines: Vec<&str> = drop_out.lines().collect();
    assert_eq!(drop_lines.len(), 2, "{drop_lines:?}");
    assert!(drop_lines[0].contains("core_lib::MovementPack"));
    assert!(drop_lines[1].contains("drop") && drop_lines[1].starts_with("    * "));

    // Unretained `apex::Runner` in `lib` must never hijack retained `bin` `Runner`.
    let lib_step = item_in_file(snap, &roles, "apex::Runner::Step", "apex/src/lib.rs");
    let bin_runner = item_in_file(snap, &roles, "apex::Runner", "apex/src/main.rs");
    let cm = depth0_multi_target(&[(lib_step, 2.0), (bin_runner, 1.0)]).await;
    let out = render_outline(&cm);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].contains("apex::Runner::Step") && lines[0].contains("apex/src/lib.rs:"));
    assert!(lines[1].contains("apex::Runner  [Enum]  apex/src/main.rs:"));
}

#[test]
fn render_outline_disambiguates_same_qn_module_and_item() {
    let cm = hand_built_same_qn_mod_and_fn();
    let outline = render_outline(&cm);
    let lines: Vec<&str> = outline.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "module ancestor must not emit fn twice:\n{outline}"
    );
    assert!(lines[0].contains("demo_crate::dup::inner"));
    assert!(lines[1].starts_with("* demo_crate::dup  [Function]"));
}
