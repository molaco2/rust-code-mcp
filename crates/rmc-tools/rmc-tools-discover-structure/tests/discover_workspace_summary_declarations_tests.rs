//! F1 (missing-derive-types): a workspace aggregate whose counted compilations are not proved
//! complete gives `incomplete` with one diagnostic that names the incomplete crates.

use super::*;
use crate::discover::response::compute_response_facts;
use rmc_tools_common::wire_shape::StatusFacts;
use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

fn aggregate_response(
    snap: &rmc_graph_store::OpenedSnapshot,
    filter: RoleFilter,
) -> DiscoverResponse {
    let context = RoleContext::new(snap).expect("role context");
    let edges = context.edges(snap, filter).expect("edges");
    let page = ListPage {
        offset: 0,
        limit: 50,
        summary: true,
    };
    let mut response =
        crate_edges_response("/workspace", None, edges, page, false).expect("crate_edges response");
    push_declarations_diagnostic(
        &mut response,
        snap,
        filter,
        "structural_summary",
        COUNTS_ARE_LOWER_BOUNDS,
    );
    response
}

fn declarations(response: &DiscoverResponse) -> Option<serde_json::Value> {
    response
        .diagnostics
        .iter()
        .find(|diagnostic| {
            matches!(
                diagnostic,
                DiscoverDiagnostic::DeclarationsIncomplete { .. }
            )
        })
        .map(|diagnostic| serde_json::to_value(diagnostic).expect("diagnostic json"))
}

#[test]
fn an_aggregate_over_a_dropped_declaration_is_incomplete_and_names_the_crate() {
    let fixture = DeclarationsFixture::new("f1-aggregate");
    let response = aggregate_response(&fixture.snapshot, RoleFilter::PRODUCTION);
    assert_eq!(
        compute_response_facts(&response),
        StatusFacts {
            answered: false,
            complete: false,
            exhaustive: true,
        },
        "{response:#?}"
    );
    let diagnostic = declarations(&response).expect("declarations_incomplete");
    assert_eq!(
        diagnostic["incomplete_crates"],
        serde_json::json!(["app"]),
        "{diagnostic:#}"
    );
    assert_eq!(diagnostic["incomplete_crate_count"], 1, "{diagnostic:#}");
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("lower bounds"),
        "{diagnostic:#}"
    );
    // With the test copies counted, the copy of `app` is incomplete too.
    let tests = aggregate_response(
        &fixture.snapshot,
        RoleFilter {
            include_tests: true,
            include_examples: false,
        },
    );
    let diagnostic = declarations(&tests).expect("declarations_incomplete");
    assert_eq!(
        diagnostic["incomplete_crates"],
        serde_json::json!(["app", "app (cfg(test) copy)"]),
        "{diagnostic:#}"
    );
}

#[test]
fn an_aggregate_over_complete_declarations_keeps_its_status() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['a', 'b']\nresolver = '2'\n",
        ),
        (
            "a/Cargo.toml",
            "[package]\nname = 'a'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nb = { path = '../b' }\n",
        ),
        ("a/src/lib.rs", "pub fn a_fn() { b::b_fn(); }\n"),
        (
            "b/Cargo.toml",
            "[package]\nname = 'b'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("b/src/lib.rs", "pub fn b_fn() {}\n"),
    ];
    let fixture =
        rmc_graph_build::WorkspaceFixture::new("f1-aggregate-complete", FILES).expect("fixture");
    let graph = fixture.declaration_graph().expect("declarations");
    let snapshot = fixture.publish(&graph).expect("publish");
    let response = aggregate_response(&snapshot, RoleFilter::PRODUCTION);
    assert!(declarations(&response).is_none(), "{response:#?}");
    assert_eq!(
        compute_response_facts(&response),
        StatusFacts::of_word("ok"),
        "{response:#?}"
    );
}
