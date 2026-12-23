use super::*;
use crate::discover::response::{compute_response_facts, response_with_candidates};
use crate::discover::test_support::{test_crate_node, test_function_node};
use crate::discover::{MatchSource, ScoreKind};
use crate::response::ListMeta;
use rmc_tools_common::wire_shape::StatusFacts;

const PRODUCTION: RoleFilter = RoleFilter::PRODUCTION;

fn diagnostic(advisory: bool) -> DiscoverDiagnostic {
    DeclarationCheck::failed(1, "test".to_string())
        .diagnostic(
            "lookup",
            "crate demo".to_string(),
            advisory,
            Vec::new(),
            "test",
        )
        .expect("a failed check gives a diagnostic")
}

fn response(
    rows: usize,
    diagnostics: Vec<DiscoverDiagnostic>,
) -> crate::discover::DiscoverResponse {
    let node = test_function_node();
    let candidates = (0..rows)
        .map(|rank| {
            crate::discover::candidates::candidate_from_node(
                &node,
                MatchSource::Exact,
                ScoreKind::Relevance,
                rank + 1,
            )
        })
        .collect();
    response_with_candidates(
        "lookup",
        "/workspace",
        None,
        ListMeta {
            total_match_count: rows,
            offset: 0,
            limit: 10,
            summary: true,
            returned_match_count: rows,
            ..Default::default()
        },
        candidates,
        diagnostics,
    )
}

#[test]
fn not_proved_declarations_never_give_empty() {
    // A miss with complete declarations is a proof of absence.
    assert_eq!(
        compute_response_facts(&response(0, Vec::new())),
        StatusFacts::of_word("empty")
    );
    // A miss is incomplete, also with an advisory diagnostic.
    for advisory in [false, true] {
        assert_eq!(
            compute_response_facts(&response(0, vec![diagnostic(advisory)])),
            StatusFacts {
                answered: false,
                complete: false,
                exhaustive: true,
            }
        );
    }
    // Rows with a partial list: incomplete; rows of a fuzzy hit: ok.
    assert_eq!(
        compute_response_facts(&response(1, vec![diagnostic(false)])),
        StatusFacts::of_word("incomplete")
    );
    assert_eq!(
        compute_response_facts(&response(1, vec![diagnostic(true)])),
        StatusFacts::of_word("ok")
    );
}

#[test]
fn a_failed_check_is_unknown_and_proves_nothing() {
    let check = DeclarationCheck::failed(2, "refused".to_string());
    assert!(!check.proves_absence());
    assert_eq!(check.not_proved(), &[0, 1]);
    let value = serde_json::to_value(diagnostic(false)).unwrap();
    assert_eq!(value["kind"], "declarations_incomplete");
    assert_eq!(value["state"], "unknown");
    assert!(
        value["message"].as_str().unwrap().contains("read failed"),
        "{value:#}"
    );
    // Fields with no information are not sent.
    assert!(
        value.get("gaps").is_none() && value.get("gap_count").is_none(),
        "{value:#}"
    );
}

#[test]
fn request_scopes_select_the_compilations_that_node_matches_scope_can_match() {
    let crates = [(1, "locomotion"), (2, "locomotion_avian"), (3, "tools")]
        .map(|(byte, name)| ScopeCompilation::of(synthetic(byte), &test_crate_node(byte, name)));
    let names = |selected: Vec<&ScopeCompilation>| {
        selected
            .iter()
            .map(|compilation| compilation.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(compilations_for_request_scope(
            &crates,
            Some("locomotion"),
            None
        )),
        ["locomotion"]
    );
    assert_eq!(
        names(compilations_for_request_scope(
            &crates,
            None,
            Some("locomotion")
        )),
        ["locomotion"]
    );
    assert_eq!(
        names(compilations_for_request_scope(
            &crates,
            None,
            Some("locomotion::gait")
        )),
        ["locomotion"]
    );
    assert_eq!(
        names(compilations_for_request_scope(&crates, None, None)).len(),
        3
    );
    assert_eq!(compilations_label(&["domain"], false), "crate domain");
    assert_eq!(
        compilations_label(&["domain", "domain"], false),
        "crate domain (2 compilations)"
    );
    assert_eq!(
        compilations_label(&["a", "b"], true),
        "the workspace (2 compilations)"
    );
}

fn synthetic(byte: u8) -> rmc_graph_model::NodeId {
    crate::discover::test_support::synthetic_node_id(byte)
}

fn declarations_json(response: &crate::discover::DiscoverResponse) -> Option<serde_json::Value> {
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
fn a_scope_mode_over_dropped_declarations_never_gives_empty() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    let fixture = DeclarationsFixture::new("f1-scope-modes");
    let snap = &fixture.snapshot;
    let rows_meaning = "the rows are true, but the test list can miss items";
    for mode in ["similar_to", "cluster", "structural"] {
        // A miss in `app` (the build dropped `Hidden`) is not a proof of absence.
        let mut miss = response(0, Vec::new());
        push_scope_declarations(
            &mut miss,
            snap,
            Some("app"),
            None,
            PRODUCTION,
            mode,
            rows_meaning,
        );
        assert_eq!(
            compute_response_facts(&miss),
            StatusFacts {
                answered: false,
                complete: false,
                exhaustive: true,
            },
            "{miss:#?}"
        );
        let diagnostic = declarations_json(&miss).expect("declarations_incomplete");
        assert_eq!(diagnostic["mode"], mode, "{diagnostic:#}");
        assert!(
            diagnostic["scope"]
                .as_str()
                .unwrap()
                .starts_with("crate app"),
            "{diagnostic:#}"
        );
        assert!(
            diagnostic.get("advisory").is_none(),
            "not advisory: {diagnostic:#}"
        );
        let message = diagnostic["message"].as_str().unwrap();
        assert!(message.contains(MISS_NOT_PROVED), "{message}");
        // A miss in the complete crate `tidy` stays a proof.
        let mut proved = response(0, Vec::new());
        push_scope_declarations(
            &mut proved,
            snap,
            Some("tidy"),
            None,
            PRODUCTION,
            mode,
            rows_meaning,
        );
        assert!(proved.diagnostics.is_empty(), "{proved:#?}");
        assert_eq!(
            compute_response_facts(&proved),
            StatusFacts::of_word("empty")
        );
        // Rows over `app` keep a non-advisory diagnostic, so the list is `incomplete`.
        let mut rows = response(1, Vec::new());
        push_scope_declarations(
            &mut rows,
            snap,
            Some("app"),
            None,
            PRODUCTION,
            mode,
            rows_meaning,
        );
        assert_eq!(
            compute_response_facts(&rows),
            StatusFacts::of_word("incomplete"),
            "{rows:#?}"
        );
        let diagnostic = declarations_json(&rows).expect("declarations_incomplete");
        assert!(
            diagnostic["message"]
                .as_str()
                .unwrap()
                .contains(rows_meaning),
            "{diagnostic:#}"
        );
    }
    // Without a scope every compilation counts, and `app` is one of them.
    let mut workspace = response(0, Vec::new());
    push_scope_declarations(
        &mut workspace,
        snap,
        None,
        None,
        PRODUCTION,
        "similar_to",
        rows_meaning,
    );
    assert_eq!(
        compute_response_facts(&workspace),
        StatusFacts {
            answered: false,
            complete: false,
            exhaustive: true,
        }
    );
    let diagnostic = declarations_json(&workspace).expect("declarations_incomplete");
    assert!(
        diagnostic["scope"]
            .as_str()
            .unwrap()
            .starts_with("the workspace ("),
        "{diagnostic:#}"
    );
    // The same read with an advisory flag keeps the status of a hit (a fuzzy lookup).
    let crates = admitted_compilations(snap, PRODUCTION).expect("compilations");
    let mut hit = response(1, Vec::new());
    hit.diagnostics.extend(request_scope_declarations(
        snap,
        &crates,
        Some("app"),
        None,
        "lookup",
        true,
        rows_meaning,
    ));
    assert_eq!(compute_response_facts(&hit), StatusFacts::of_word("ok"));
    assert!(declarations_json(&hit).is_some());
}

/// Step 4a (output-7): the declaration scope of a request follows its role filter. By default
/// only the base compilations count; `include_tests` adds the `cfg(test)` copies, and the
/// diagnostic names the incomplete compilations.
#[test]
fn the_declaration_scope_follows_the_role_filter() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    let fixture = DeclarationsFixture::new("f1-role-scope");
    let snap = &fixture.snapshot;
    let labels = |filter| {
        admitted_compilations(snap, filter)
            .expect("admitted compilations")
            .into_iter()
            .map(|compilation| compilation.label)
            .collect::<Vec<_>>()
    };
    let tests = RoleFilter {
        include_tests: true,
        include_examples: false,
    };
    assert_eq!(labels(PRODUCTION), ["app", "tidy"]);
    assert_eq!(
        labels(tests),
        [
            "app",
            "app (cfg(test) copy)",
            "tidy",
            "tidy (cfg(test) copy)"
        ]
    );
    let read = |filter| {
        let mut miss = response(0, Vec::new());
        push_scope_declarations(
            &mut miss,
            snap,
            Some("app"),
            None,
            filter,
            "cluster",
            "rows",
        );
        declarations_json(&miss).expect("declarations_incomplete")
    };
    // Production: the lib of `app`, with its one gap.
    let production = read(PRODUCTION);
    assert_eq!(production["scope"], "crate app", "{production:#}");
    assert_eq!(
        production["incomplete_crates"],
        serde_json::json!(["app"]),
        "{production:#}"
    );
    let production_gaps = production["gap_count"].as_u64().expect("gap count");
    assert!(production_gaps >= 1, "{production:#}");
    // With test code: the lib and its copy, and the copy repeats the gap.
    let with_tests = read(tests);
    assert_eq!(
        with_tests["scope"], "crate app (2 compilations)",
        "{with_tests:#}"
    );
    assert_eq!(
        with_tests["incomplete_crates"],
        serde_json::json!(["app", "app (cfg(test) copy)"]),
        "{with_tests:#}"
    );
    assert!(
        with_tests["gap_count"].as_u64().expect("gap count") > production_gaps,
        "{with_tests:#}"
    );
}

#[test]
fn unavailable_files_are_named_once_and_counted_in_full() {
    use rmc_graph_model::SourceFileId;
    let file = |path: &str, byte: u8, compilation: u8| UnavailableDeclarations {
        path: path.to_string(),
        file: SourceFileId::from_raw_bytes([byte; 32]),
        compilation: synthetic(compilation),
    };
    // Scope 1: two files (a recovered parse in the lib and its `cfg(test)` copy), 12 in all.
    // Scope 2: the same file in another compilation, and a gap.
    let check = DeclarationCheck::from_results(vec![
        DeclarationCompleteness::Unavailable {
            files: vec![file("src/a.rs", 1, 1), file("src/b.rs", 2, 1)],
            total_files: 12,
            truncated: true,
        },
        DeclarationCompleteness::Incomplete {
            gaps: Vec::new(),
            total_gaps: 1,
            unavailable: vec![file("src/a.rs", 1, 2)],
            total_unavailable: 1,
            truncated: false,
        },
    ]);
    let value = serde_json::to_value(
        check
            .diagnostic(
                "lookup",
                "crate demo".to_string(),
                false,
                Vec::new(),
                "test",
            )
            .expect("not complete"),
    )
    .unwrap();
    // output-9 step 6: `unavailable_files` counts distinct files. The first read listed 2 of its
    // 12 files, so the distinct count is a lower bound, and the pairs are counted apart.
    assert_eq!(value["unavailable_files"], 2, "{value:#}");
    assert_eq!(value["unavailable_file_compilations"], 13, "{value:#}");
    assert_eq!(value["unavailable_files_lower_bound"], true, "{value:#}");
    assert_eq!(
        value["unavailable"],
        serde_json::json!([
            {"file": "src/a.rs", "reason": NO_DECLARATIONS_KEY, "compilations": 2},
            {"file": "src/b.rs", "reason": NO_DECLARATIONS_KEY, "compilations": 1}
        ]),
        "{value:#}"
    );
    assert_eq!(value["truncated"], true, "{value:#}");
}

#[test]
fn the_unavailable_file_list_stops_at_its_cap() {
    use rmc_graph_model::SourceFileId;
    let files = (0..UNAVAILABLE_FILE_CAP + 3)
        .map(|index| UnavailableDeclarations {
            path: format!("src/f{index:02}.rs"),
            file: SourceFileId::from_raw_bytes([index as u8; 32]),
            compilation: synthetic(1),
        })
        .collect::<Vec<_>>();
    let total_files = files.len();
    let check = DeclarationCheck::from_results(vec![DeclarationCompleteness::Unavailable {
        files,
        total_files,
        truncated: false,
    }]);
    let value = serde_json::to_value(
        check
            .diagnostic(
                "lookup",
                "crate demo".to_string(),
                false,
                Vec::new(),
                "test",
            )
            .expect("not complete"),
    )
    .unwrap();
    assert_eq!(value["unavailable_files"], UNAVAILABLE_FILE_CAP + 3);
    assert_eq!(
        value["unavailable"].as_array().unwrap().len(),
        UNAVAILABLE_FILE_CAP
    );
    assert!(value.get("unavailable_file_compilations").is_none());
    assert!(value.get("unavailable_files_lower_bound").is_none());
}

/// output-9 step 6: one file with no key in a lib and its `cfg(test)` copy is one file, not two
/// (output-9 gave `unavailable_files: 2` with one listed file).
#[test]
fn a_file_with_no_key_in_two_compilations_counts_one_time() {
    use rmc_graph_model::SourceFileId;
    let file = |compilation: u8| UnavailableDeclarations {
        path: "crates/coordination/src/testing.rs".to_string(),
        file: SourceFileId::from_raw_bytes([7; 32]),
        compilation: synthetic(compilation),
    };
    let check = DeclarationCheck::from_results(vec![
        DeclarationCompleteness::Unavailable {
            files: vec![file(1)],
            total_files: 1,
            truncated: false,
        },
        DeclarationCompleteness::Unavailable {
            files: vec![file(2)],
            total_files: 1,
            truncated: false,
        },
    ]);
    assert_eq!(check.unavailable_files(), 1);
    assert!(!check.unavailable_files_lower_bound());
    let value = serde_json::to_value(
        check
            .diagnostic(
                "workspace_overview",
                "the workspace".to_string(),
                false,
                Vec::new(),
                "test",
            )
            .expect("not complete"),
    )
    .unwrap();
    assert_eq!(value["unavailable_files"], 1, "{value:#}");
    assert_eq!(value["unavailable_file_compilations"], 2, "{value:#}");
    assert_eq!(value["unavailable"][0]["compilations"], 2, "{value:#}");
    assert!(
        value["message"]
            .as_str()
            .unwrap()
            .contains("1 file of the scope has no Declarations key"),
        "{value:#}"
    );
}

/// Output-9 step 3: the gap sample is the first gaps of all scopes by file, span, and reason, so
/// it does not change with the scope order or with the stored gap ids.
#[test]
fn the_gap_sample_has_a_stable_order() {
    use rmc_graph_model::ResolutionGapKind;
    let gap = |path: &str, start: u32, compilation: u8| DeclarationGapRow {
        path: Some(path.to_string()),
        span: Some((start, start + 1)),
        reason: ResolutionGapKind::UnresolvedPath,
        file: None,
        compilation: Some(synthetic(compilation)),
    };
    let incomplete = |gaps: Vec<DeclarationGapRow>| DeclarationCompleteness::Incomplete {
        total_gaps: gaps.len(),
        gaps,
        unavailable: Vec::new(),
        total_unavailable: 0,
        truncated: false,
    };
    let first = || {
        incomplete(vec![
            gap("src/z.rs", 1, 1),
            gap("src/m.rs", 9, 1),
            gap("src/m.rs", 2, 1),
        ])
    };
    let second = || {
        incomplete(vec![
            gap("src/a.rs", 7, 2),
            gap("src/m.rs", 2, 2),
            gap("src/b.rs", 3, 2),
            gap("src/c.rs", 4, 2),
        ])
    };
    let sample = |results| {
        let value = serde_json::to_value(
            DeclarationCheck::from_results(results)
                .diagnostic(
                    "lookup",
                    "crate demo".to_string(),
                    false,
                    Vec::new(),
                    "test",
                )
                .expect("not complete"),
        )
        .unwrap();
        value["gaps"]
            .as_array()
            .expect("gap sample")
            .iter()
            .map(|gap| {
                (
                    gap["file"].as_str().unwrap().to_string(),
                    gap["byte_start"].as_u64().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected: Vec<(String, u64)> = [
        ("src/a.rs", 7),
        ("src/b.rs", 3),
        ("src/c.rs", 4),
        ("src/m.rs", 2),
        ("src/m.rs", 9),
    ]
    .iter()
    .map(|(file, start)| (file.to_string(), *start))
    .collect();
    assert_eq!(sample(vec![first(), second()]), expected);
    // The other scope order gives the same sample; the gap at src/m.rs:2 of two compilations
    // shows one time.
    assert_eq!(sample(vec![second(), first()]), expected);
}
