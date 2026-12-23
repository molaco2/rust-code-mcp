use std::collections::BTreeSet;

use crate::{ContextView, NavStep, NavigationTarget, Navigator, TrailKind, ViewOptions};
use rmc_graph_build::WorkspaceFixture;

const BEVY_PLUGIN_LIB: &str = "\
pub trait MyPlugin { fn build(&self); }
pub struct AppPlugin;
pub fn register(_sys: fn()) {}
pub fn my_system() {}
impl MyPlugin for AppPlugin { fn build(&self) { register(my_system); } }
impl UnknownExternalPlugin for AppPlugin { fn build(&self) { register(my_system); } }
pub fn setup_with_local_fn() {
    fn local_register() { register(my_system); }
    local_register();
}
#[cfg(test)]
mod tests {
    #[test]
    fn registers_in_test() { super::register(super::my_system); }
}
";

const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    ),
    ("src/lib.rs", BEVY_PLUGIN_LIB),
];

fn sorted_callers(view: &ContextView) -> Vec<String> {
    let mut names: Vec<String> = view
        .callgraph()
        .expect("call slice")
        .callers()
        .iter()
        .map(|row| row.caller_qualified_name.clone().unwrap_or_default())
        .collect();
    names.sort();
    names
}

fn kind_set(kind: &str) -> BTreeSet<String> {
    BTreeSet::from([kind.to_string()])
}

#[test]
fn issue_04_bevy_system_references_surface_in_show_callers_and_follow_trail() {
    let fixture = WorkspaceFixture::new("issue-04-ref-owners", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("build graph");
    let snap = fixture.publish(&graph).expect("publish snapshot");
    let target = NavigationTarget::QualifiedName("app::my_system".to_string());
    let nav = Navigator::new(&snap);
    let focus = nav.goto_target(target.clone()).expect("goto my_system");
    let expected = vec![
        "app",
        "app::<AppPlugin as app::MyPlugin>::build",
        "app::setup_with_local_fn",
    ];

    // Default show_callers excludes non-call registrations; include_references=true surfaces all
    // three production owners (modeled trait impl, span-recovered local fn, module fallback).
    assert!(sorted_callers(&nav.show_callers(&focus, 1).expect("default")).is_empty());
    let with_refs = nav
        .show_callers_with_options(&focus, 1, None, true)
        .expect("include_references");
    assert_eq!(sorted_callers(&with_refs), expected);
    assert_eq!(
        with_refs.callgraph().expect("cg").excluded_callers().test,
        1
    );

    // caller_crate and caller_target_kinds filters apply to incoming reference rows.
    let same_crate = nav
        .show_callers_with_options(&focus, 1, Some("app"), true)
        .expect("same crate");
    assert_eq!(sorted_callers(&same_crate), expected);
    let other_crate = nav
        .show_callers_with_options(&focus, 1, Some("other"), true)
        .expect("other crate");
    assert!(sorted_callers(&other_crate).is_empty());
    assert_eq!(
        sorted_callers(&with_refs.filter_callgraph_target_kinds(Some(&kind_set("lib")), None)),
        expected
    );

    let test_nav =
        Navigator::new(&snap).with_view_options(ViewOptions::default().with_roles(true, false));
    let with_tests = test_nav
        .show_callers_with_options(&focus, 1, None, true)
        .expect("with tests");
    let test_only = with_tests.filter_callgraph_target_kinds(Some(&kind_set("test")), None);
    assert_eq!(
        sorted_callers(&test_only),
        vec!["app::tests::registers_in_test"]
    );

    // follow_trail(references) agrees on all three production sites and callable attribution.
    let trail_view = nav
        .follow_trail(target, &[NavStep::FollowTrail(TrailKind::References)])
        .expect("references trail");
    let mut trail_owners: Vec<(Option<&str>, Option<&str>)> = trail_view
        .trail()
        .iter()
        .filter_map(|slot| slot.reference_site())
        .map(|s| (s.consumer_function.as_deref(), s.consumer_module.as_deref()))
        .collect();
    trail_owners.sort();
    assert_eq!(
        trail_owners,
        vec![
            (None, Some("app")),
            (
                Some("app::<AppPlugin as app::MyPlugin>::build"),
                Some("app")
            ),
            (Some("app::setup_with_local_fn"), Some("app")),
        ]
    );
}
