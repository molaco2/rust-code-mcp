//! Output-9 step 4: the callers of the copies of a declaration and their role filter, the kind
//! filters of the two call lists, the zoom-in salience of types, the exports of a module, the
//! re-export neighbors, and the copy that a file-span target takes. A real Cargo workspace, planned
//! and published by `WorkspaceFixture`, gives the lib and its `cfg(test)` copy.

use super::*;
use crate::context::CallSlice;
use crate::{NeighborKind, ViewOptions};
use rmc_graph_build::WorkspaceFixture;
use std::collections::BTreeSet;

const LIB: &str = "pub mod kinds;\npub mod users;\n\npub fn target() {}\n\npub fn prod_caller() {\n    target();\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn calls_target() {\n        super::target();\n    }\n}\n";

const USERS: &str = "use crate::kinds::{Popular, Rare};\npub use crate::kinds::Popular as Again;\n\nfn private_helper() {}\n\npub fn one() -> Popular {\n    private_helper();\n    Popular\n}\n\npub fn two() -> Popular {\n    Popular\n}\n\npub fn three(_rare: Rare) -> Popular {\n    Popular\n}\n";

const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("src/lib.rs", LIB),
    ("src/kinds.rs", "pub struct Popular;\npub struct Rare;\n"),
    ("src/users.rs", USERS),
];

struct Published {
    _fixture: WorkspaceFixture,
    snapshot: OpenedSnapshot,
}

fn published(name: &str) -> Published {
    let fixture = WorkspaceFixture::new(name, FILES).expect("write fixture");
    let graph = fixture
        .declaration_graph()
        .expect("plan and build the graph");
    let snapshot = fixture.publish(&graph).expect("publish the graph");
    Published {
        _fixture: fixture,
        snapshot,
    }
}

fn target(name: &str) -> NavigationTarget {
    NavigationTarget::QualifiedName(name.to_string())
}

fn caller_names(view: &crate::ContextView) -> Vec<String> {
    let mut names: Vec<String> = view
        .callgraph()
        .expect("call slice")
        .callers()
        .iter()
        .map(|site| site.caller_qualified_name.clone().unwrap_or_default())
        .collect();
    names.sort();
    names
}

#[test]
fn the_callers_of_the_cfg_test_copy_come_back_only_with_include_tests() {
    let fixture = published("view-call-roles-callers");
    let nav = Navigator::new(&fixture.snapshot);
    let view = nav.goto_target(target("app::target")).expect("goto target");

    // By default only the production caller stays, and the test caller is counted.
    let calls = nav.show_callers(&view, 1).expect("show callers");
    assert_eq!(caller_names(&calls), ["app::prod_caller"]);
    let slice = calls.callgraph().expect("call slice");
    assert_eq!(
        slice.excluded_callers().test,
        1,
        "{:?}",
        slice.excluded_callers()
    );
    assert!(!slice.role_filter().include_tests);

    // With include_tests, the call in the `cfg(test)` copy comes back. The production call, which
    // both compilations hold, is one row.
    let nav = Navigator::new(&fixture.snapshot)
        .with_view_options(ViewOptions::default().with_roles(true, false));
    let calls = nav.show_callers(&view, 1).expect("show callers with tests");
    assert_eq!(
        caller_names(&calls),
        ["app::prod_caller", "app::tests::calls_target"]
    );
    assert_eq!(
        calls.callgraph().expect("slice").excluded_callers().total(),
        0
    );
}

#[test]
fn a_file_span_target_takes_the_copy_that_a_name_target_takes() {
    let fixture = published("view-call-roles-span");
    let start = LIB.find("pub fn target").expect("target start") as u32;
    let end = start + "pub fn target() {}".len() as u32;
    let by_span = Location::from_file_span(&fixture.snapshot, "src/lib.rs", Span::new(start, end))
        .expect("span target");
    let by_name = Location::from_qualified(&fixture.snapshot, "app::target").expect("name target");
    assert_eq!(by_span, by_name);
}

#[test]
fn a_type_ranks_by_its_referrers_in_zoom_in() {
    let fixture = published("view-call-roles-zoom");
    let nav = Navigator::new(&fixture.snapshot);
    let module = nav.goto_target(target("app::kinds")).expect("goto kinds");
    let (_, pick) = nav.zoom_in_with_pick(&module).expect("zoom in");
    let first = &pick.candidates[0];
    assert_eq!(first.qualified_name(), "app::kinds::Popular");
    let salience = first.salience().expect("module rule salience");
    assert_eq!(salience.referrers, Some(3), "{salience:?}");
    assert_eq!(salience.callers, None);
    let rare = pick
        .candidates
        .iter()
        .find(|candidate| candidate.qualified_name() == "app::kinds::Rare")
        .expect("Rare candidate");
    assert_eq!(rare.salience().expect("salience").referrers, Some(1));
    assert!(pick.rule.contains("referrers"), "{}", pick.rule);
}

#[test]
fn the_exports_of_a_module_are_the_names_that_it_makes_visible_outside_it() {
    let fixture = published("view-call-roles-exports");
    let nav = Navigator::new(&fixture.snapshot);
    let module = nav.goto_target(target("app::users")).expect("goto users");
    let names: BTreeSet<&str> = module
        .exports()
        .iter()
        .map(|binding| binding.visible_name.as_str())
        .collect();
    for public in ["Again", "one", "two", "three"] {
        assert!(names.contains(public), "{public}: {names:?}");
    }
    for private in ["Popular", "Rare", "private_helper"] {
        assert!(!names.contains(private), "{private}: {names:?}");
    }
}

#[test]
fn a_re_export_neighbor_shows_once_with_the_kind_of_its_item() {
    let fixture = published("view-call-roles-reexport");
    let nav = Navigator::new(&fixture.snapshot);
    let popular = nav
        .goto_target(target("app::kinds::Popular"))
        .expect("goto Popular");
    let reexports: Vec<_> = popular
        .neighbors()
        .iter()
        .filter(|neighbor| neighbor.kind() == NeighborKind::Reexport)
        .collect();
    assert_eq!(reexports.len(), 1, "{reexports:?}");
    assert_eq!(reexports[0].label(), "app::users::Again");
    assert_eq!(reexports[0].item_kind(), Some(ItemKind::Struct));
}

fn site(caller_kind: &str, callee_kind: &str) -> EnrichedCallSite {
    EnrichedCallSite {
        caller_qualified_name: Some(format!("{caller_kind}::caller")),
        caller_target_kind: Some(caller_kind.to_string()),
        callee_qualified_name: format!("{callee_kind}::callee"),
        callee_target_kind: Some(callee_kind.to_string()),
        file: "src/lib.rs".to_string(),
        start: 0,
        end: 1,
        category: "Other".to_string(),
        reference_kind: "direct_call".to_string(),
    }
}

#[test]
fn a_caller_kind_filters_only_the_callers_and_a_callee_kind_only_the_callees() {
    // The focus is a lib function: its callers are the other side of each caller row, and its
    // callees the other side of each callee row.
    let callers = vec![site("bin", "lib"), site("lib", "lib")];
    let callees = vec![site("lib", "lib"), site("lib", "bin")];
    let bin: BTreeSet<String> = ["bin".to_string()].into();

    let mut slice = CallSlice::new(callers.clone(), callees.clone(), None, None, 1);
    slice.apply_target_kind_filters(Some(&bin), None);
    assert_eq!(slice.callers().len(), 1);
    assert_eq!(
        slice.callers()[0].caller_target_kind.as_deref(),
        Some("bin")
    );
    assert_eq!(slice.callees().len(), 2, "a caller kind keeps every callee");

    let mut slice = CallSlice::new(callers, callees, None, None, 1);
    slice.apply_target_kind_filters(None, Some(&bin));
    assert_eq!(slice.callers().len(), 2, "a callee kind keeps every caller");
    assert_eq!(slice.callees().len(), 1);
    assert_eq!(
        slice.callees()[0].callee_target_kind.as_deref(),
        Some("bin")
    );
}

fn collect_tree_callers(node: &CallGraphNode, out: &mut BTreeSet<String>) {
    for child in &node.callees {
        out.insert(child.fn_qualified_name.clone());
        collect_tree_callers(child, out);
    }
}

fn has_cycle_flag(node: &CallGraphNode) -> bool {
    node.truncated_at_cycle || node.callees.iter().any(has_cycle_flag)
}

#[test]
fn reverse_call_graph_handles_diamond_copies_roles_and_real_cycles() {
    // Diamond + shorter path:
    //   target <- a_branch <- z_shared <- top_caller   (z_shared reached at depth 2 via a_branch)
    //   target <- z_shared <- top_caller               (z_shared reached at depth 1 directly)
    // Plus a #[cfg(test)] caller of `target`, and a true mutual cycle `cyc_a <-> cyc_b`.
    const DIAMOND_FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = 'diamond'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "src/lib.rs",
            r#"
pub fn target() {}

pub fn a_branch() {
    target();
}

pub fn z_shared() {
    target();
    a_branch();
}

pub fn top_caller() {
    z_shared();
}

pub fn cyc_a() {
    cyc_b();
}

pub fn cyc_b() {
    cyc_a();
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_caller() {
        super::target();
    }
}
"#,
        ),
    ];
    let fixture = WorkspaceFixture::new("view-diamond-dfs", DIAMOND_FILES).expect("write fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snapshot = fixture.publish(&graph).expect("publish graph");

    let nav_prod = Navigator::new(&snapshot);
    let view = nav_prod
        .goto_target(target("diamond::target"))
        .expect("goto target");
    let calls_prod = nav_prod
        .show_callers(&view, 2)
        .expect("show callers depth 2");
    let tree_prod = calls_prod
        .callgraph()
        .expect("callgraph")
        .callers_tree()
        .expect("callers_tree");

    assert!(
        !has_cycle_flag(tree_prod),
        "diamond must not falsely set truncated_at_cycle: {tree_prod:#?}"
    );
    let mut prod_names = BTreeSet::new();
    collect_tree_callers(tree_prod, &mut prod_names);
    assert_eq!(
        prod_names,
        BTreeSet::from([
            "diamond::a_branch".to_string(),
            "diamond::z_shared".to_string(),
            "diamond::top_caller".to_string(),
        ]),
        "depth-2 reverse tree must find top_caller via z_shared even when a_branch visits z_shared first, and exclude #[cfg(test)] caller by default"
    );

    // Match BFS recursive_callers_count(target, 2) for production graph.
    let target_id = view.focus().node_id().expect("target id");
    let bfs = snapshot
        .recursive_callers_count(target_id, 2)
        .expect("bfs recursive_callers_count");
    assert_eq!(
        prod_names.len(),
        bfs.transitive_callers,
        "DFS tree distinct callers must match BFS"
    );

    // With include_tests=true, the #[cfg(test)] caller appears via copies_of without duplicating prod callers.
    let nav_tests =
        Navigator::new(&snapshot).with_view_options(ViewOptions::default().with_roles(true, false));
    let calls_tests = nav_tests
        .show_callers(&view, 2)
        .expect("show callers depth 2 with tests");
    let tree_tests = calls_tests
        .callgraph()
        .expect("callgraph")
        .callers_tree()
        .expect("callers_tree");
    let mut test_names = BTreeSet::new();
    collect_tree_callers(tree_tests, &mut test_names);
    assert!(
        test_names.contains("diamond::tests::test_caller"),
        "include_tests must surface cfg(test) callers in reverse tree: {test_names:?}"
    );
    assert_eq!(
        test_names.len(),
        4,
        "no duplicate production callers: {test_names:?}"
    );

    // Genuine mutual recursion still triggers truncated_at_cycle.
    let cyc_view = nav_prod
        .goto_target(target("diamond::cyc_a"))
        .expect("goto cyc_a");
    let cyc_calls = nav_prod.show_callers(&cyc_view, 3).expect("cyc callers");
    let cyc_tree = cyc_calls
        .callgraph()
        .expect("callgraph")
        .callers_tree()
        .expect("callers_tree");
    assert!(
        has_cycle_flag(cyc_tree),
        "true mutual recursion must set truncated_at_cycle: {cyc_tree:#?}"
    );
}

#[test]
fn goto_crate_exports_and_new_trails_work_end_to_end() {
    let fixture = published("view-exports-trails");
    let nav = Navigator::new(&fixture.snapshot);

    // 1. Crate focus (`Location::Crate`) resolves root module exports (previously empty).
    let crate_id = fixture
        .snapshot
        .lookup_all_by_qualified_name("app")
        .expect("lookup app nodes")
        .into_iter()
        .find_map(|(id, node)| (node.kind == NodeKind::Crate).then_some(id))
        .expect("crate node for app");
    let crate_view = nav
        .goto(Location::Crate(crate_id))
        .expect("goto Location::Crate(app)");
    assert!(matches!(crate_view.focus(), Location::Crate(_)));
    let crate_export_names: BTreeSet<&str> = crate_view
        .exports()
        .iter()
        .map(|b| b.visible_name.as_str())
        .collect();
    assert!(
        crate_export_names.contains("target") && crate_export_names.contains("prod_caller"),
        "Location::Crate must resolve root module exports: {crate_export_names:?}"
    );

    // 2. ExportsKind::Declared returns only pub use re-exports; consumer + declared is rejected.
    let nav_declared = Navigator::new(&fixture.snapshot)
        .with_view_options(ViewOptions::default().with_exports_kind(crate::ExportsKind::Declared));
    let users_declared = nav_declared
        .goto_target(target("app::users"))
        .expect("declared reexports");
    let declared_names: BTreeSet<&str> = users_declared
        .exports()
        .iter()
        .map(|b| b.visible_name.as_str())
        .collect();
    assert_eq!(declared_names, BTreeSet::from(["Again"]));

    let nav_bad = Navigator::new(&fixture.snapshot).with_view_options(
        ViewOptions::default()
            .with_exports_kind(crate::ExportsKind::Declared)
            .with_exports_consumer(Some("app".to_string())),
    );
    assert!(
        nav_bad.goto_target(target("app::users")).is_err(),
        "exports_consumer + exports_kind=declared must be refused"
    );

    // 3. ExportsKind::Reexports with consumer.
    let nav_reexports = Navigator::new(&fixture.snapshot).with_view_options(
        ViewOptions::default()
            .with_exports_kind(crate::ExportsKind::Reexports)
            .with_exports_consumer(Some("app".to_string())),
    );
    let users_reexports = nav_reexports
        .goto_target(target("app::users"))
        .expect("reexports");
    let reexport_names: BTreeSet<&str> = users_reexports
        .exports()
        .iter()
        .map(|b| b.visible_name.as_str())
        .collect();
    assert_eq!(reexport_names, BTreeSet::from(["Again"]));

    // 4. TrailKind::References (ungrouped & group_by_module).
    let pop_refs = nav
        .follow_trail(
            target("app::kinds::Popular"),
            &[NavStep::FollowTrail(TrailKind::References)],
        )
        .expect("references trail");
    assert!(!pop_refs.trail().is_empty());
    assert!(
        pop_refs
            .trail()
            .iter()
            .all(|s| s.kind() == NeighborKind::Reference && s.reference_site().is_some())
    );

    let pop_summary = nav
        .follow_trail(
            target("app::kinds::Popular"),
            &[NavStep::FollowTrailGrouped {
                kind: TrailKind::References,
                group_by_module: true,
            }],
        )
        .expect("grouped references trail");
    assert!(!pop_summary.trail().is_empty());
    assert!(pop_summary.trail().iter().any(
        |s| s.label() == "app::users" && s.usage_summary().is_some_and(|u| u.total_count >= 3)
    ));

    // 5. TrailKind::Importers.
    let pop_importers = nav
        .follow_trail(
            target("app::kinds::Popular"),
            &[NavStep::FollowTrail(TrailKind::Importers)],
        )
        .expect("importers trail");
    assert!(pop_importers.trail().iter().any(|s| {
        s.kind() == NeighborKind::Importer
            && s.label() == "app::users"
            && s.binding()
                .is_some_and(|b| b.visible_name == "Popular" || b.visible_name == "Again")
    }));

    // 6. TrailKind::Dependencies (module focus).
    let users_deps = nav
        .follow_trail(
            target("app::users"),
            &[NavStep::FollowTrail(TrailKind::Dependencies)],
        )
        .expect("dependencies trail");
    let kinds_dep = users_deps
        .trail()
        .iter()
        .find(|s| s.label() == "app::kinds")
        .expect("app::users depends on app::kinds");
    assert_eq!(kinds_dep.kind(), NeighborKind::Dependency);
    let dep = kinds_dep.dependency().expect("dependency detail");
    assert!(dep.import_count >= 2 && dep.usage_count >= 1);
    assert!(dep.imports.iter().any(|b| b.visible_name == "Popular"));

    // 7. group_by_module on non-References is rejected.
    assert!(
        nav.follow_trail(
            target("app::kinds::Popular"),
            &[NavStep::FollowTrailGrouped {
                kind: TrailKind::Importers,
                group_by_module: true,
            }],
        )
        .is_err()
    );
}

#[test]
fn external_symbol_targets_resolve_and_support_importers_and_references_trails() {
    // Put `ext_dep` in a separate directory OUTSIDE the workspace root so Cargo / native
    // extraction models `ext_dep::ExternalToken` as a genuine `NodeKind::ExternalSymbol`.
    let ext_dir = tempfile::tempdir().expect("ext tempdir");
    std::fs::create_dir_all(ext_dir.path().join("src")).expect("ext src dir");
    std::fs::write(
        ext_dir.path().join("Cargo.toml"),
        "[package]\nname = \"ext_dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write ext Cargo.toml");
    std::fs::write(
        ext_dir.path().join("src/lib.rs"),
        "pub struct ExternalToken { pub value: u32 }\n",
    )
    .expect("write ext lib.rs");
    let app_cargo = format!(
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\next_dep = {{ path = {:?} }}\n",
        ext_dir.path().display().to_string()
    );
    let files: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
        ),
        ("app/Cargo.toml", &app_cargo),
        (
            "app/src/lib.rs",
            "use ext_dep::ExternalToken;\n\npub fn make_token() -> ExternalToken {\n    ExternalToken { value: 7 }\n}\n",
        ),
    ];
    let fixture = WorkspaceFixture::new("view-external-symbol-trails", files).expect("write");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish");

    let (ext_id, ext_node) = snap
        .lookup_by_qualified_name("ext_dep::ExternalToken")
        .expect("lookup")
        .expect("ext_dep::ExternalToken must exist");
    assert_eq!(ext_node.kind, NodeKind::ExternalSymbol);

    // Resolves by BOTH qualified name AND node ID.
    assert_eq!(
        Location::from_qualified(&snap, "ext_dep::ExternalToken").expect("by name"),
        Location::ExternalSymbol(ext_id)
    );
    assert_eq!(
        Location::from_node_id(&snap, &ext_id.to_hex()).expect("by node_id"),
        Location::ExternalSymbol(ext_id)
    );

    let nav = Navigator::new(&snap);
    let ext_view = nav
        .goto_target(target("ext_dep::ExternalToken"))
        .expect("goto ExternalSymbol");
    assert_eq!(ext_view.scale(), ContextScale::ExternalSymbol);

    // Importers trail returns the workspace module importing the external symbol.
    let importers = nav
        .follow_trail(
            target("ext_dep::ExternalToken"),
            &[NavStep::FollowTrail(TrailKind::Importers)],
        )
        .expect("external importers trail");
    assert!(
        importers.trail().iter().any(|s| {
            s.kind() == NeighborKind::Importer
                && s.label() == "app"
                && s.binding()
                    .is_some_and(|b| b.visible_name == "ExternalToken")
        }),
        "expected app importer of ExternalToken: {:#?}",
        importers.trail()
    );

    // References trail (both raw and grouped by module) matches snap queries on ExternalSymbol.
    let refs = nav
        .follow_trail(
            NavigationTarget::NodeId(ext_id.to_hex()),
            &[NavStep::FollowTrail(TrailKind::References)],
        )
        .expect("external references trail by node_id");
    assert_eq!(
        refs.trail().len(),
        snap.usages_of(ext_id).expect("usages_of").len()
    );

    let grouped = nav
        .follow_trail(
            target("ext_dep::ExternalToken"),
            &[NavStep::FollowTrailGrouped {
                kind: TrailKind::References,
                group_by_module: true,
            }],
        )
        .expect("external grouped references trail");
    assert_eq!(
        grouped.trail().len(),
        snap.who_uses_summary(ext_id)
            .expect("who_uses_summary")
            .len()
    );

    // Workspace-only operations refuse cleanly on ExternalSymbol; non-module Dependencies is empty.
    assert!(nav.zoom_in(&ext_view).is_err());
    assert!(nav.zoom_out(&ext_view).is_err());
    assert!(nav.show_body(&ext_view).is_err());
    let ext_deps = nav
        .follow_trail(
            target("ext_dep::ExternalToken"),
            &[NavStep::FollowTrail(TrailKind::Dependencies)],
        )
        .expect("dependencies on non-module returns empty trail");
    assert!(ext_deps.trail().is_empty());
}

#[test]
fn reverse_call_graph_enforces_budget_during_expansion_on_layered_diamond_dag() {
    // 8 layers x 3 callers per layer = 25 distinct functions, 3^8 = 6,561 paths (>118,000 tokens
    // if expanded completely). With budget=2_000, traversal must abort immediately on the first
    // node crossing the budget instead of materializing all 6,561+ nodes.
    let mut src = String::from("pub fn l0_0() -> u32 { 1 }\n");
    for layer in 1..=8 {
        for idx in 0..3 {
            src.push_str(&format!("pub fn l{layer}_{idx}() -> u32 {{\n"));
            if layer == 1 {
                src.push_str("    l0_0()\n");
            } else {
                let prev = layer - 1;
                src.push_str(&format!("    l{prev}_0() + l{prev}_1() + l{prev}_2()\n"));
            }
            src.push_str("}\n");
        }
    }
    let files: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = \"dag\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", &src),
    ];
    let fixture = WorkspaceFixture::new("view-layered-diamond-budget", files).expect("write");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish");

    let budget = 2_000;
    let nav = Navigator::new(&snap).with_budget(budget);
    let view = nav.goto_target(target("dag::l0_0")).expect("goto l0_0");
    let err = nav
        .show_callers(&view, 8)
        .expect_err("layered diamond DAG must abort on budget overflow");
    match err {
        ViewError::ViewTooLarge {
            tokens,
            budget: reported_budget,
        } => {
            assert_eq!(reported_budget, budget);
            assert!(
                tokens > budget && tokens <= budget + 18,
                "must fail fast on first overflowing node (tokens={tokens}, budget={budget})"
            );
        }
        other => panic!("expected ViewError::ViewTooLarge, got {other:?}"),
    }
}
