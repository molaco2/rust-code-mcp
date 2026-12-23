//! F1 (missing-derive-types) on a real Cargo workspace: `empty` only when the declarations of the
//! searched scope are complete, `incomplete` when the build dropped a declaration.

use super::*;
use crate::discover::DiscoverDiagnostic;
use crate::discover::response::compute_response_facts;
use rmc_tools_common::wire_shape::StatusFacts;
use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

const INCOMPLETE_MISS: StatusFacts = StatusFacts {
    answered: false,
    complete: false,
    exhaustive: true,
};

fn page() -> ListPage {
    ListPage {
        offset: 0,
        limit: 20,
        summary: true,
    }
}

fn lookup_params(name: &str, fuzzy: bool, crate_name: Option<&str>) -> crate::params::LookupParams {
    crate::params::LookupParams {
        name: name.to_string(),
        fuzzy,
        scope: crate_name.map(|crate_name| DiscoverScope {
            crate_name: Some(crate_name.to_string()),
            module: None,
        }),
        kind: None,
        min_score: None,
        include_tests: None,
        include_examples: None,
    }
}

fn run_lookup(
    fixture: &DeclarationsFixture,
    params: crate::params::LookupParams,
) -> DiscoverResponse {
    let directory = fixture.root().display().to_string();
    lookup_in_snapshot(
        &directory,
        fixture.root(),
        &fixture.snapshot,
        true,
        params,
        page(),
        false,
    )
    .expect("lookup")
}

/// The `declarations_incomplete` diagnostic of a response, as JSON.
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
fn a_lookup_of_a_dropped_declaration_is_incomplete_never_empty() {
    let fixture = DeclarationsFixture::new("f1-dropped");
    let response = run_lookup(&fixture, lookup_params("app::dropped::Hidden", false, None));
    assert!(response.candidates.is_empty(), "{response:#?}");
    assert_eq!(
        compute_response_facts(&response),
        INCOMPLETE_MISS,
        "{response:#?}"
    );
    let diagnostic = declarations(&response).expect("declarations_incomplete");
    assert_eq!(
        diagnostic["kind"], "declarations_incomplete",
        "{diagnostic:#}"
    );
    assert_eq!(diagnostic["state"], "incomplete", "{diagnostic:#}");
    // Production code by default: the lib of `app`, not its cfg(test) copy.
    assert_eq!(diagnostic["scope"], "crate app", "{diagnostic:#}");
    let mut with_tests = lookup_params("app::dropped::Hidden", false, None);
    with_tests.include_tests = Some(true);
    let with_tests = declarations(&run_lookup(&fixture, with_tests)).expect("declarations");
    assert_eq!(
        with_tests["scope"], "crate app (2 compilations)",
        "{with_tests:#}"
    );
    let gap = diagnostic["gaps"]
        .as_array()
        .and_then(|gaps| {
            gaps.iter()
                .find(|gap| gap["file"] == "app/src/dropped.rs")
                .cloned()
        })
        .expect("the gap of the dropped declaration");
    assert_eq!(gap["reason"], "generated_macro", "{diagnostic:#}");
    assert!(
        gap["byte_start"].is_u64() && gap["byte_end"].is_u64(),
        "{diagnostic:#}"
    );
    // The response gives the gap's lines from the snapshot's checked line table.
    let mut gap = gap;
    let annotated =
        rmc_tools_common::source_lines::LineLocator::new(&fixture.snapshot).annotate(&mut gap);
    assert_eq!(annotated, 1, "{gap:#}");
    assert_eq!(gap["line_start"], 1, "the attribute line: {gap:#}");
    assert!(gap["line_end"].as_u64() >= Some(1), "{gap:#}");
    // The same name in a fuzzy miss is also incomplete.
    let fuzzy = run_lookup(&fixture, lookup_params("Hidden", true, Some("app")));
    assert!(fuzzy.candidates.is_empty(), "{fuzzy:#?}");
    assert_eq!(
        compute_response_facts(&fuzzy),
        INCOMPLETE_MISS,
        "{fuzzy:#?}"
    );
}

#[test]
fn a_miss_in_complete_declarations_is_empty() {
    let fixture = DeclarationsFixture::new("f1-complete");
    let response = run_lookup(&fixture, lookup_params("tidy::absent_fn", false, None));
    assert!(declarations(&response).is_none(), "{response:#?}");
    assert_eq!(
        compute_response_facts(&response),
        StatusFacts::of_word("empty"),
        "{response:#?}"
    );
    let fuzzy = run_lookup(&fixture, lookup_params("absent_fn", true, Some("tidy")));
    assert!(declarations(&fuzzy).is_none(), "{fuzzy:#?}");
    assert_eq!(
        compute_response_facts(&fuzzy),
        StatusFacts::of_word("empty"),
        "{fuzzy:#?}"
    );
    // A name outside the workspace crates is no workspace declaration.
    let external = run_lookup(&fixture, lookup_params("serde::Serialize", false, None));
    assert!(declarations(&external).is_none(), "{external:#?}");
    assert_eq!(
        compute_response_facts(&external),
        StatusFacts::of_word("empty"),
        "{external:#?}"
    );
    assert!(
        external.diagnostics.iter().any(|diagnostic| matches!(
            diagnostic,
            DiscoverDiagnostic::LookupMiss {
                reason: "not_a_workspace_crate",
                ..
            }
        )),
        "{external:#?}"
    );
}

#[test]
fn a_fuzzy_hit_in_an_incomplete_scope_is_incomplete_matching_semantic_modes() {
    let fixture = DeclarationsFixture::new("f1-fuzzy-hit");
    let response = run_lookup(&fixture, lookup_params("kept", true, Some("app")));
    assert!(
        response
            .candidates
            .iter()
            .any(|candidate| candidate.qualified_name.as_deref() == Some("app::dropped::kept")),
        "{response:#?}"
    );
    // Final-review `01/I-3`: fuzzy lookup in a scope with dropped declarations uses the same
    // non-advisory completeness rule as `by_content` (semantic/hybrid), `similar_to`, and
    // `cluster`, so `status.complete` is `false` instead of contradicting "more matches can be
    // missing".
    assert_eq!(
        compute_response_facts(&response),
        StatusFacts::of_word("incomplete"),
        "{response:#?}"
    );
    assert!(
        !rmc_tools_discover_model::discover::response::compute_response_facts(&response).complete,
        "{response:#?}"
    );
    let diagnostic = declarations(&response).expect("non-advisory declarations_incomplete");
    assert!(
        diagnostic.get("advisory").is_none(),
        "fuzzy lookup must not mark declarations_incomplete advisory: {diagnostic:#}"
    );
    // An exact hit needs no diagnostic and stays complete.
    let exact = run_lookup(&fixture, lookup_params("app::dropped::kept", false, None));
    assert_eq!(exact.candidates.len(), 1, "{exact:#?}");
    assert!(declarations(&exact).is_none(), "{exact:#?}");
    assert_eq!(compute_response_facts(&exact), StatusFacts::of_word("ok"));
    assert!(
        rmc_tools_discover_model::discover::response::compute_response_facts(&exact).complete,
        "{exact:#?}"
    );
}

#[test]
fn list_contents_of_an_incomplete_module_is_incomplete_with_its_rows() {
    let fixture = DeclarationsFixture::new("f1-list");
    let directory = fixture.root().display().to_string();
    let list = |name: &str| {
        let params: ListContentsParams =
            serde_json::from_value(serde_json::json!({ "target": { "qualified_name": name } }))
                .expect("list_contents params");
        list_contents_in_snapshot(&directory, &fixture.snapshot, params, page(), false)
            .expect("list_contents")
    };
    let dropped = list("app::dropped");
    assert!(
        dropped
            .candidates
            .iter()
            .any(|candidate| candidate.qualified_name.as_deref() == Some("app::dropped::kept")),
        "{dropped:#?}"
    );
    assert_eq!(
        compute_response_facts(&dropped),
        StatusFacts::of_word("incomplete"),
        "{dropped:#?}"
    );
    let diagnostic = declarations(&dropped).expect("declarations_incomplete");
    assert_eq!(diagnostic["scope"], "module app::dropped", "{diagnostic:#}");
    let clean = list("app::clean");
    assert!(declarations(&clean).is_none(), "{clean:#?}");
    assert_eq!(
        compute_response_facts(&clean),
        StatusFacts::of_word("ok"),
        "{clean:#?}"
    );
}

/// True when the diagnostic names a gap in `file`.
fn has_gap_in(diagnostic: &serde_json::Value, file: &str) -> bool {
    diagnostic["gaps"]
        .as_array()
        .is_some_and(|gaps| gaps.iter().any(|gap| gap["file"] == file))
}

#[test]
fn a_miss_through_a_reexported_module_reads_the_target_crate() {
    let fixture = DeclarationsFixture::with_files(
        "f1-reexport",
        rmc_tools_test_support::declarations_fixture::REEXPORT_FILES,
    );
    // The facade spelling of a kept item resolves.
    let present = run_lookup(
        &fixture,
        lookup_params("reex_a::inner::present", false, None),
    );
    assert_eq!(present.candidates.len(), 1, "{present:#?}");
    // `reex_a`'s own declarations and root bindings are complete: only the walk into the
    // re-exported module `reex_b::inner` finds the dropped `Deep`.
    for name in ["reex_a::inner::Deep", "reex_a::hop::again::Deep"] {
        let response = run_lookup(&fixture, lookup_params(name, false, None));
        assert!(response.candidates.is_empty(), "{name}: {response:#?}");
        assert_eq!(
            compute_response_facts(&response),
            INCOMPLETE_MISS,
            "{name}: {response:#?}"
        );
        let diagnostic = declarations(&response).expect("declarations_incomplete");
        assert!(
            has_gap_in(&diagnostic, "reex_b/src/inner.rs"),
            "{name}: the gap of the target crate: {diagnostic:#}"
        );
        assert!(
            diagnostic["scope"]
                .as_str()
                .is_some_and(|scope| scope.contains("reex_b")),
            "{name}: {diagnostic:#}"
        );
    }
    // A glob of the incomplete module: the frontend gives the glob a Bindings gap.
    let glob = run_lookup(&fixture, lookup_params("reex_a::glob::Deep", false, None));
    assert!(glob.candidates.is_empty(), "{glob:#?}");
    assert_eq!(compute_response_facts(&glob), INCOMPLETE_MISS, "{glob:#?}");
}

#[test]
fn a_miss_through_a_complete_reexport_chain_is_empty() {
    let fixture = DeclarationsFixture::with_files(
        "f1-reexport-complete",
        rmc_tools_test_support::declarations_fixture::REEXPORT_FILES,
    );
    let shown = run_lookup(&fixture, lookup_params("tidy_a::inner::Shown", false, None));
    assert_eq!(shown.candidates.len(), 1, "{shown:#?}");
    let missing = run_lookup(
        &fixture,
        lookup_params("tidy_a::inner::Missing", false, None),
    );
    assert!(missing.candidates.is_empty(), "{missing:#?}");
    assert!(declarations(&missing).is_none(), "{missing:#?}");
    assert_eq!(
        compute_response_facts(&missing),
        StatusFacts::of_word("empty"),
        "{missing:#?}"
    );
}

fn crate_scope(crate_name: &str) -> DiscoverScope {
    DiscoverScope {
        crate_name: Some(crate_name.to_string()),
        module: None,
    }
}

#[test]
fn a_filter_over_an_incomplete_crate_is_incomplete_with_its_rows() {
    let fixture = DeclarationsFixture::new("f1-filters");
    let directory = fixture.root().display().to_string();
    let signature = |crate_name: &str| {
        let params = BySignatureParams {
            scope: crate_scope(crate_name),
            min_param_count: None,
            has_param_type: None,
            returns_type_pattern: None,
            is_async: None,
            self_kind: None,
            include_tests: None,
            include_examples: None,
        };
        by_signature_in_snapshot(&directory, &fixture.snapshot, params, page(), false)
            .expect("by_signature")
    };
    // `app` keeps its functions, but the build dropped `Hidden`: the rows are true and the list
    // is not proved complete.
    let app = signature("app");
    assert!(
        app.candidates
            .iter()
            .any(|candidate| candidate.qualified_name.as_deref() == Some("app::dropped::kept")),
        "{app:#?}"
    );
    assert_eq!(
        compute_response_facts(&app),
        StatusFacts::of_word("incomplete"),
        "{app:#?}"
    );
    let diagnostic = declarations(&app).expect("declarations_incomplete");
    assert_eq!(diagnostic["mode"], "by_signature", "{diagnostic:#}");
    assert_eq!(diagnostic["scope"], "crate app", "{diagnostic:#}");
    assert_eq!(diagnostic["state"], "incomplete", "{diagnostic:#}");
    assert!(diagnostic.get("advisory").is_none(), "{diagnostic:#}");
    assert!(
        has_gap_in(&diagnostic, "app/src/dropped.rs"),
        "{diagnostic:#}"
    );
    // A crate with complete declarations stays `ok`.
    let tidy = signature("tidy");
    assert!(!tidy.candidates.is_empty(), "{tidy:#?}");
    assert!(declarations(&tidy).is_none(), "{tidy:#?}");
    assert_eq!(
        compute_response_facts(&tidy),
        StatusFacts::of_word("ok"),
        "{tidy:#?}"
    );

    // The attribute of the dropped item has no row: before F1 this miss was `empty`.
    let attribute = |crate_name: &str| {
        let params = ByAttributeParams {
            pattern: "unproved_attribute".to_string(),
            scope: crate_scope(crate_name),
            include_doc_matches: None,
            include_tests: None,
            include_examples: None,
        };
        by_attribute_in_snapshot(&directory, &fixture.snapshot, params, page())
            .expect("by_attribute")
    };
    let dropped = attribute("app");
    assert!(dropped.candidates.is_empty(), "{dropped:#?}");
    assert_eq!(
        compute_response_facts(&dropped),
        INCOMPLETE_MISS,
        "{dropped:#?}"
    );
    let diagnostic = declarations(&dropped).expect("declarations_incomplete");
    assert_eq!(diagnostic["mode"], "by_attribute", "{diagnostic:#}");
    let clean = attribute("tidy");
    assert!(declarations(&clean).is_none(), "{clean:#?}");
    assert_eq!(
        compute_response_facts(&clean),
        StatusFacts::of_word("empty"),
        "{clean:#?}"
    );
}

/// One crate that re-exports an item from its root, and a module with hidden items.
const VIA_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nmembers = ['ra']\nresolver = '2'\n",
    ),
    (
        "ra/Cargo.toml",
        "[package]\nname = 'ra'\nversion = '0.1.0'\nedition = '2021'\n",
    ),
    ("ra/src/lib.rs", "pub mod id;\npub use id::Thing;\n"),
    (
        "ra/src/id.rs",
        "pub struct Thing;\n\npub(crate) fn helper() {}\n\nfn private() {}\n",
    ),
];

#[test]
fn a_lookup_through_a_re_export_gives_its_via_path() {
    let fixture = DeclarationsFixture::with_files("o7-16a-via", VIA_FILES);
    let facade = run_lookup(&fixture, lookup_params("ra::Thing", false, None));
    assert_eq!(facade.candidates.len(), 1, "{facade:#?}");
    let row = &facade.candidates[0];
    assert_eq!(row.qualified_name.as_deref(), Some("ra::id::Thing"));
    assert_eq!(
        row.details.as_ref().expect("details")["via"],
        serde_json::json!([{
            "path": "ra::Thing",
            "file": "ra/src/lib.rs",
            "line_start": 2,
            "line_end": 2,
            "use_path": "id::Thing"
        }]),
        "{row:#?}"
    );
    // The definition's own name goes through no re-export.
    let own = run_lookup(&fixture, lookup_params("ra::id::Thing", false, None));
    assert_eq!(own.candidates.len(), 1, "{own:#?}");
    assert!(own.candidates[0].details.is_none(), "{own:#?}");
}

#[test]
fn a_pub_only_list_counts_the_items_that_it_hides() {
    let fixture = DeclarationsFixture::with_files("o7-16a-pub-only", VIA_FILES);
    let directory = fixture.root().display().to_string();
    let list = |pub_only: bool| {
        let params: ListContentsParams = serde_json::from_value(serde_json::json!({
            "target": { "qualified_name": "ra::id" },
            "pub_only": pub_only,
        }))
        .expect("list_contents params");
        list_contents_in_snapshot(&directory, &fixture.snapshot, params, page(), false)
            .expect("list_contents")
    };
    let public = list(true);
    let names = public
        .candidates
        .iter()
        .filter_map(|candidate| candidate.qualified_name.as_deref())
        .collect::<Vec<_>>();
    assert_eq!(names, ["ra::id::Thing"], "{public:#?}");
    let metadata = public
        .summary
        .as_ref()
        .and_then(|summary| summary.mode_metadata.as_ref())
        .expect("mode metadata");
    let filter = &metadata["visibility_filter"];
    assert_eq!(filter["removed"], 2, "{metadata:#}");
    let by_visibility = filter["removed_by_visibility"]
        .as_object()
        .expect("by visibility");
    assert_eq!(
        by_visibility
            .values()
            .filter_map(serde_json::Value::as_u64)
            .sum::<u64>(),
        2,
        "{metadata:#}"
    );
    assert_eq!(
        by_visibility.get("pub(crate)"),
        Some(&serde_json::json!(1)),
        "{metadata:#}"
    );
    assert_eq!(
        by_visibility.get("private"),
        Some(&serde_json::json!(1)),
        "{metadata:#}"
    );
    // With no `pub_only`, no filter block. An identity resolution has no other metadata to send
    // (on-point slice 1, proposal 7.1.5: the resolution echo is gone), so there is none.
    let all = list(false);
    let metadata = all
        .summary
        .as_ref()
        .and_then(|summary| summary.mode_metadata.as_ref());
    assert!(
        metadata.is_none_or(|metadata| metadata.get("visibility_filter").is_none()),
        "{metadata:#?}"
    );
}

/// 2026-12-14 (v7 run p6b-v7-07-T #97/#98): a file-range target inside a declaration that the
/// build dropped names the dropped declaration, its lines and its reason, and says what to send
/// instead. A range of a kept item in the same file still resolves.
#[test]
fn a_file_range_inside_a_dropped_declaration_names_it() {
    let fixture = DeclarationsFixture::new("f1-dropped-range");
    let snap = &fixture.snapshot;
    let target = |line: u32| NavigationTargetParams {
        file: Some("app/src/dropped.rs".into()),
        line_start: Some(line),
        line_end: Some(line),
        ..Default::default()
    };

    // Line 1 is the attribute the gap names; line 2 is the rest of the dropped struct, after the
    // gap and before the kept item.
    for line in [1, 2] {
        let error = resolve_navigation_target(snap, &target(line)).expect_err("Hidden has no node");
        let data = error.data.as_ref().expect("error data");
        assert_eq!(data["kind"], "unresolved_name", "line {line}: {data:#}");
        let dropped = &data["dropped_declaration"];
        assert_eq!(dropped["file"], "app/src/dropped.rs", "line {line}: {data:#}");
        assert_eq!(dropped["line_start"], 1, "line {line}: {data:#}");
        assert!(dropped["reason"].is_string(), "line {line}: {data:#}");
        assert!(
            error
                .message
                .contains("the build dropped the declaration at app/src/dropped.rs:1-")
                && error.message.contains("by_content"),
            "line {line}: {}",
            error.message
        );
    }

    let (_, kept) = resolve_navigation_target(snap, &target(4)).expect("kept resolves");
    assert_eq!(kept.qualified_name, "app::dropped::kept");
}
