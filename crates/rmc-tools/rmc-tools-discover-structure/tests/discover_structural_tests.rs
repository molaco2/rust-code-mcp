// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::discover::*;

#[tokio::test]
async fn structural_syntax_preflight_estimates_and_refuses_without_scanning() {
    let temp = tempfile::tempdir().expect("tempdir");
    let workspace = temp.path().join("workspace");
    let _cleanup = persist_synthetic_cluster_snapshot(&workspace);
    let backend = resolve_embedding_backend_for_mcp(None, &workspace).unwrap();
    let paths = ProjectPaths::from_directory(&workspace, &backend);
    let guard = test_guard(&workspace);
    let evidence = test_evidence(&guard, &paths);
    let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
    std::fs::write(
        workspace.join("src/private_only.rs"),
        "fn private_function_absent_from_graph() {}\n",
    )
    .expect("write graph-independent Rust source");
    std::fs::create_dir_all(workspace.join("target/generated")).expect("target dir");
    std::fs::write(
        workspace.join("target/generated/ignored.rs"),
        "fn generated() {}\n",
    )
    .expect("write excluded Rust source");

    let estimate = structural(
        &workspace.display().to_string(),
        &workspace,
        &readiness,
        StructuralParams {
            role: StructuralRole::FunctionBodyPattern,
            scope: None,
            item_kinds: None,
            required_derives: None,
            include_tests: None,
            skip_tests: None,
            patterns: None,
            estimate_only: Some(true),
            max_scan_items: None,
            consumer_target_kinds: None,
            target_kinds: None,
            source_scope: None,
            include_examples: None,
            include_bounded: None,
            pub_only: None,
            max_cycle_length: None,
        },
        cluster_page(),
    )
    .await
    .expect("structural estimate-only response");
    let estimated_items = estimate
        .work
        .as_ref()
        .and_then(|work| work.estimated_scan_items)
        .expect("Rust source-file estimate");
    let expected_files =
        count_workspace_rust_source_files(&workspace).expect("confined Rust source enumeration");
    assert_eq!(
        expected_files, 2,
        "lib.rs plus private_only.rs count; target/generated/ignored.rs does not"
    );
    assert_eq!(estimated_items, expected_files);
    let work = estimate.work.unwrap();
    assert_eq!(work.status, ReadWorkStatus::Skipped);
    assert_eq!(work.scan_unit, "rust_source_files");
    // output-9 step 8: the computation status is sent as `scan`, not as a second `status`.
    let work_json = serde_json::to_value(&work).expect("work json");
    assert_eq!(work_json["scan"], "skipped", "{work_json:#}");
    assert!(work_json.get("status").is_none(), "{work_json:#}");

    let refused = structural(
        &workspace.display().to_string(),
        &workspace,
        &readiness,
        StructuralParams {
            role: StructuralRole::Unsafe,
            scope: None,
            item_kinds: None,
            required_derives: None,
            include_tests: None,
            skip_tests: None,
            patterns: None,
            estimate_only: None,
            max_scan_items: Some(estimated_items - 1),
            consumer_target_kinds: None,
            target_kinds: None,
            source_scope: None,
            include_examples: None,
            include_bounded: None,
            pub_only: None,
            max_cycle_length: None,
        },
        cluster_page(),
    )
    .await
    .expect("structural max-scan refusal");
    let work = refused.work.expect("refusal work report");
    assert_eq!(work.status, ReadWorkStatus::Refused);
    assert_eq!(work.scan_unit, "rust_source_files");
    assert_eq!(work.scanned_items, None);
    assert_eq!(work.reason, Some("max_scan_items"));
}

fn role_params(role: StructuralRole, crate_name: &str) -> StructuralParams {
    StructuralParams {
        role,
        scope: Some(crate::params::DiscoverScope {
            crate_name: Some(crate_name.to_string()),
            module: None,
        }),
        item_kinds: None,
        required_derives: None,
        include_tests: None,
        skip_tests: None,
        patterns: None,
        estimate_only: None,
        max_scan_items: None,
        consumer_target_kinds: None,
        target_kinds: None,
        source_scope: None,
        include_examples: None,
        include_bounded: None,
        pub_only: None,
        max_cycle_length: None,
    }
}

fn role_declarations(response: &DiscoverResponse) -> Option<serde_json::Value> {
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

/// Step 2b (output-7): a role whose scope has a dropped declaration never gives `empty`.
#[tokio::test]
async fn a_role_over_dropped_declarations_never_gives_empty() {
    use crate::discover::response::compute_response_facts;
    use rmc_tools_common::wire_shape::StatusFacts;
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    let fixture = DeclarationsFixture::new("f1-structural-roles");
    let snap = &fixture.snapshot;
    let dir = Path::new("/workspace");
    let run = |role, crate_name| {
        role_response(
            "/workspace",
            dir,
            snap,
            role_params(role, crate_name),
            cluster_page(),
        )
    };
    // `app` has no `pub use`, but the build dropped `Hidden`: the miss is not proved.
    let miss = run(StructuralRole::PubUsePubType, "app")
        .await
        .expect("app response");
    assert!(miss.candidates.is_empty(), "{miss:#?}");
    assert_eq!(
        compute_response_facts(&miss),
        StatusFacts {
            answered: false,
            complete: false,
            exhaustive: true,
        },
        "{miss:#?}"
    );
    let diagnostic = role_declarations(&miss).expect("declarations_incomplete");
    assert_eq!(diagnostic["mode"], "structural", "{diagnostic:#}");
    assert!(
        diagnostic["scope"]
            .as_str()
            .unwrap()
            .starts_with("crate app"),
        "{diagnostic:#}"
    );
    // `tidy` is complete: its miss stays a proof.
    let proved = run(StructuralRole::PubUsePubType, "tidy")
        .await
        .expect("tidy response");
    assert!(role_declarations(&proved).is_none(), "{proved:#?}");
    assert_eq!(
        compute_response_facts(&proved),
        StatusFacts::of_word("empty"),
        "{proved:#?}"
    );
    // `dead_pub` also counts the uses of every other crate, so it reads the whole workspace:
    // the rows of the complete crate `tidy` are not proved while `app` is incomplete.
    let dead = run(StructuralRole::DeadPub, "tidy")
        .await
        .expect("dead_pub response");
    assert!(!dead.candidates.is_empty(), "{dead:#?}");
    assert_eq!(
        compute_response_facts(&dead),
        StatusFacts::of_word("incomplete"),
        "{dead:#?}"
    );
    let diagnostic = role_declarations(&dead).expect("declarations_incomplete");
    assert!(
        diagnostic["scope"]
            .as_str()
            .unwrap()
            .starts_with("the workspace ("),
        "{diagnostic:#}"
    );
    assert!(
        diagnostic["message"]
            .as_str()
            .unwrap()
            .contains("a row can be wrong"),
        "{diagnostic:#}"
    );
}

/// Step 4a (output-7): the declaration scope of a role follows the code that the role reads:
/// production code by default, test code with `include_tests: true` (or the deprecated
/// `skip_tests: false`), and the consumer kinds of `dead_pub`. Since output-9 step 5, `unsafe`
/// follows the same rule.
#[test]
fn the_role_filter_of_a_structural_role_follows_its_request() {
    use crate::params::CrateTargetKind;
    let filter = |role, edit: &dyn Fn(&mut StructuralParams)| {
        let mut params = role_params(role, "app");
        edit(&mut params);
        let filter = structural_role_filter(&params);
        (filter.include_tests, filter.include_examples)
    };
    let none = |_: &mut StructuralParams| {};
    assert_eq!(filter(StructuralRole::Recursion, &none), (false, false));
    assert_eq!(
        filter(StructuralRole::Recursion, &|params| params.skip_tests =
            Some(false)),
        (true, false)
    );
    assert_eq!(
        filter(StructuralRole::Recursion, &|params| params.include_tests =
            Some(true)),
        (true, false)
    );
    assert_eq!(filter(StructuralRole::DeadPub, &none), (true, true));
    assert_eq!(
        filter(StructuralRole::DeadPub, &|params| {
            params.consumer_target_kinds = Some(vec![CrateTargetKind::Lib, CrateTargetKind::Bin]);
        }),
        (false, false)
    );
    // Output-9 step 5: `unsafe` follows the role rule of every mode. Before, it always read test
    // code and the examples; a test, example, or bench kind in `target_kinds` now turns that role
    // on.
    assert_eq!(filter(StructuralRole::Unsafe, &none), (false, false));
    assert_eq!(
        filter(StructuralRole::Unsafe, &|params| {
            params.target_kinds = Some(vec![CrateTargetKind::Lib]);
        }),
        (false, false)
    );
    assert_eq!(
        filter(StructuralRole::Unsafe, &|params| params.include_tests =
            Some(true)),
        (true, false)
    );
    assert_eq!(
        filter(StructuralRole::Unsafe, &|params| {
            params.target_kinds = Some(vec![CrateTargetKind::Test]);
        }),
        (true, false)
    );
    assert_eq!(
        filter(StructuralRole::Unsafe, &|params| {
            params.target_kinds = Some(vec![CrateTargetKind::Bench]);
        }),
        (false, true)
    );
    for role in [
        StructuralRole::Recursion,
        StructuralRole::UnboundedChannel,
        StructuralRole::FunctionBodyPattern,
        StructuralRole::MutStatic,
        StructuralRole::MissingDocs,
        StructuralRole::MissingRequiredDerive,
        StructuralRole::Unsafe,
    ] {
        assert_eq!(
            filter(role, &|params| params.include_examples = Some(true)),
            (false, true)
        );
    }
}

#[test]
fn a_source_scan_reads_the_compilations_that_its_role_filter_admits() {
    use rmc_graph_roles::RoleFilter;
    use rmc_tools_test_support::role_fixture::RoleFixture;
    let fixture = RoleFixture::new("structural-scan-roles");
    let snap = &fixture.snapshot;
    let skipped = |filter: RoleFilter, crate_name: Option<&str>| {
        let admitted = admitted_compilation_ids(snap, filter).expect("admitted compilations");
        let diagnostic = scan_role_filter_diagnostic(
            snap,
            crate_name,
            filter,
            &admitted,
            StructuralRole::FunctionBodyPattern,
        )
        .expect("role filter diagnostic");
        match diagnostic {
            Some(DiscoverDiagnostic::RoleFilter {
                skipped_files_by_role,
                excluded_by_role,
                message,
                ..
            }) => {
                assert!(excluded_by_role.is_empty(), "{message}");
                assert!(message.contains("function_body_pattern"), "{message}");
                Some((
                    skipped_files_by_role.test,
                    skipped_files_by_role.test_support,
                    skipped_files_by_role.example_bench,
                ))
            }
            None => None,
            Some(other) => panic!("unexpected diagnostic {other:?}"),
        }
    };
    // Production code only: the integration test and the `cfg(test)` module file, the
    // test-support library, and the example and the bench are not read.
    assert_eq!(skipped(RoleFilter::default(), None), Some((2, 1, 2)));
    assert_eq!(
        skipped(
            RoleFilter {
                include_tests: false,
                include_examples: true,
            },
            None,
        ),
        Some((2, 1, 0))
    );
    assert_eq!(
        skipped(
            RoleFilter {
                include_tests: true,
                include_examples: false,
            },
            None,
        ),
        Some((0, 0, 2))
    );
    assert_eq!(skipped(RoleFilter::ALL, None), None);
    // A crate scope counts only the files of the compilations with that name: `app` has the
    // `cfg(test)` module file; its integration test and its example are other crates.
    assert_eq!(skipped(RoleFilter::default(), Some("app")), Some((1, 0, 0)));
    assert_eq!(skipped(RoleFilter::default(), Some("shared")), None);
}

/// Output-7 step 5: `dead_pub` removes the rows in code that only a dev-dependency feature keeps,
/// and `include_tests: true` keeps them.
#[tokio::test]
async fn dead_pub_removes_rows_that_only_a_dev_dependency_feature_keeps() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['app', 'support']\nresolver = '2'\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n\
             [dependencies]\nsupport = { path = '../support' }\n\
             [dev-dependencies]\nsupport = { path = '../support', features = ['test-support'] }\n",
        ),
        ("app/src/lib.rs", "pub fn app() { support::used(); }\n"),
        (
            "support/Cargo.toml",
            "[package]\nname = 'support'\nversion = '0.1.0'\nedition = '2021'\n\
             [features]\ntest-support = []\n",
        ),
        (
            "support/src/lib.rs",
            "pub fn used() {}\npub fn unused() {}\n\
             #[cfg(any(test, feature = \"test-support\"))]\npub mod helpers {\n    pub fn mock() {}\n}\n",
        ),
    ];
    let fixture =
        rmc_graph_build::WorkspaceFixture::new("dead-pub-gated", FILES).expect("write fixture");
    fixture
        .build(
            rmc_graph_build::BuildOptions {
                force_rebuild: true,
                ..rmc_graph_build::BuildOptions::legacy_cargo()
            },
            rmc_graph_build::FixturePolicy::Production,
        )
        .expect("build and publish the fixture");
    let snap = fixture.snapshot().expect("open the snapshot");
    let dir = fixture.root().display().to_string();
    let names = |response: &DiscoverResponse| -> Vec<String> {
        response
            .candidates
            .iter()
            .filter_map(|candidate| candidate.qualified_name.clone())
            .collect()
    };
    let removed = |response: &DiscoverResponse| {
        response
            .diagnostics
            .iter()
            .find_map(|diagnostic| match diagnostic {
                DiscoverDiagnostic::RoleFilter {
                    excluded_by_role, ..
                } => Some(*excluded_by_role),
                _ => None,
            })
    };

    let default = role_response(
        &dir,
        fixture.root(),
        &snap,
        role_params(StructuralRole::DeadPub, "support"),
        cluster_page(),
    )
    .await
    .expect("dead_pub response");
    assert!(
        names(&default).contains(&"support::unused".to_owned()),
        "{default:#?}"
    );
    assert!(
        !names(&default).iter().any(|name| name.contains("helpers")),
        "{default:#?}"
    );
    assert_eq!(
        removed(&default).map(|removed| removed.test_support),
        Some(1),
        "{default:#?}"
    );
    // Output-9 step 5: the diagnostic reports the row filter that the request used. A default
    // request sets neither flag, so both are false (before, `include_examples` said true).
    let reported = default
        .diagnostics
        .iter()
        .find_map(|diagnostic| match diagnostic {
            DiscoverDiagnostic::RoleFilter {
                include_tests,
                include_examples,
                ..
            } => Some((*include_tests, *include_examples)),
            _ => None,
        });
    assert_eq!(reported, Some((false, false)), "{default:#?}");

    let mut params = role_params(StructuralRole::DeadPub, "support");
    params.include_tests = Some(true);
    let kept = role_response(&dir, fixture.root(), &snap, params, cluster_page())
        .await
        .expect("dead_pub response with test code");
    assert!(
        names(&kept).contains(&"support::helpers::mock".to_owned()),
        "{kept:#?}"
    );
    assert_eq!(removed(&kept), None, "{kept:#?}");

    // Step 11 (output-7): the deprecated `skip_tests: false` reads as `include_tests: true`, and
    // the `role_filter` diagnostic names the new parameter.
    let mut params = role_params(StructuralRole::DeadPub, "support");
    params.skip_tests = Some(false);
    let alias = role_response(&dir, fixture.root(), &snap, params, cluster_page())
        .await
        .expect("dead_pub response with the deprecated alias");
    assert_eq!(names(&alias), names(&kept), "{alias:#?}");
    let note = alias
        .diagnostics
        .iter()
        .find_map(|diagnostic| match diagnostic {
            DiscoverDiagnostic::RoleFilter {
                deprecated_parameter,
                excluded_by_role,
                ..
            } => {
                assert!(excluded_by_role.is_empty(), "{alias:#?}");
                deprecated_parameter.clone()
            }
            _ => None,
        });
    let note = note.expect("the deprecated parameter is named");
    assert!(note.contains("use include_tests"), "{note}");
    assert!(note.contains("read as include_tests=true"), "{note}");
}

/// Step 11 (output-7): `structural` takes `include_tests` as every discover mode does. The old
/// `skip_tests` is read only when `include_tests` is absent.
#[test]
fn structural_include_tests_wins_over_the_deprecated_skip_tests() {
    let mut params = role_params(StructuralRole::Recursion, "app");
    assert!(!params.include_tests());
    assert_eq!(params.deprecated_skip_tests(), None);
    params.include_tests = Some(true);
    assert!(params.include_tests());
    params.skip_tests = Some(true);
    assert!(params.include_tests(), "include_tests wins");
    let note = params.deprecated_skip_tests().expect("note");
    assert!(
        note.contains("ignored, because include_tests is set"),
        "{note}"
    );
    params.include_tests = None;
    assert!(!params.include_tests());
    params.skip_tests = Some(false);
    assert!(params.include_tests());
}

fn audit_incomplete(response: &DiscoverResponse) -> Option<serde_json::Value> {
    response
        .diagnostics
        .iter()
        .find(|diagnostic| matches!(diagnostic, DiscoverDiagnostic::AuditIncomplete { .. }))
        .map(|diagnostic| serde_json::to_value(diagnostic).expect("diagnostic json"))
}

fn row_names(response: &DiscoverResponse) -> Vec<String> {
    let mut names = response
        .candidates
        .iter()
        .filter_map(|candidate| candidate.qualified_name.clone())
        .collect::<Vec<_>>();
    names.sort();
    names
}

/// Step 7 (output-7): the audit roles do not refuse on graph uncertainty. They give the proved
/// rows, status `incomplete`, and an `audit_incomplete` diagnostic; a complete scope stays `ok`
/// or `empty`; a bad parameter is still a request error.
#[tokio::test]
async fn an_audit_role_gives_its_proved_rows_under_graph_uncertainty() {
    use crate::discover::response::compute_response_facts;
    use rmc_tools_common::wire_shape::StatusFacts;
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    let fixture = DeclarationsFixture::new("s7-audit-roles");
    let snap = &fixture.snapshot;
    let dir = Path::new("/workspace");
    let run = |role, crate_name| {
        role_response(
            "/workspace",
            dir,
            snap,
            role_params(role, crate_name),
            cluster_page(),
        )
    };

    // `app`: the build dropped `Hidden`, so the audit read an uncertain region.
    let docs = run(StructuralRole::MissingDocs, "app")
        .await
        .expect("app missing_docs");
    assert_eq!(
        row_names(&docs),
        ["app::clean::present", "app::dropped::kept"],
        "{docs:#?}"
    );
    assert_eq!(
        compute_response_facts(&docs),
        StatusFacts::of_word("incomplete"),
        "{docs:#?}"
    );
    let audit = audit_incomplete(&docs).expect("audit_incomplete");
    assert_eq!(audit["mode"], "structural", "{audit:#}");
    assert_eq!(audit["role"], "missing_docs", "{audit:#}");
    assert_eq!(audit["scope"], "crate app", "{audit:#}");
    assert!(
        audit["uncertainty_count"].as_u64().unwrap() > 0,
        "{audit:#}"
    );
    assert!(
        audit["by_class"]
            .as_object()
            .unwrap()
            .keys()
            .any(|class| class.starts_with("declarations:")),
        "{audit:#}"
    );
    assert!(audit.get("unproved_findings").is_none(), "{audit:#}");
    assert!(
        audit["message"]
            .as_str()
            .unwrap()
            .contains("a miss is not a proof of absence"),
        "{audit:#}"
    );
    assert_eq!(audit["sample_files"][0], "app/src/dropped.rs", "{audit:#}");
    assert!(audit.get("actions").is_none(), "{audit:#}");

    // A miss over the uncertain scope is not a proof of absence.
    let derives = run(StructuralRole::MissingRequiredDerive, "app")
        .await
        .expect("app missing_required_derive");
    assert!(derives.candidates.is_empty(), "{derives:#?}");
    assert_eq!(
        compute_response_facts(&derives),
        StatusFacts {
            answered: false,
            complete: false,
            exhaustive: true,
        },
        "{derives:#?}"
    );
    assert!(audit_incomplete(&derives).is_some(), "{derives:#?}");

    // `tidy` is complete: its rows stay `ok`, and its miss stays a proof.
    let tidy = run(StructuralRole::MissingDocs, "tidy")
        .await
        .expect("tidy missing_docs");
    assert_eq!(row_names(&tidy), ["tidy::tidy_fn"], "{tidy:#?}");
    assert!(audit_incomplete(&tidy).is_none(), "{tidy:#?}");
    assert_eq!(
        compute_response_facts(&tidy),
        StatusFacts::of_word("ok"),
        "{tidy:#?}"
    );
    let statics = run(StructuralRole::MutStatic, "tidy")
        .await
        .expect("tidy mut_static");
    assert!(statics.candidates.is_empty(), "{statics:#?}");
    assert_eq!(
        compute_response_facts(&statics),
        StatusFacts::of_word("empty"),
        "{statics:#?}"
    );
    assert_eq!(
        statics
            .scope
            .as_ref()
            .and_then(|scope| scope.crate_name.as_deref()),
        Some("tidy"),
        "the response echoes the scope that the role applied"
    );

    // Without a crate scope, the read is the workspace, and the diagnostic names the action.
    let mut params = role_params(StructuralRole::MutStatic, "app");
    params.scope = None;
    let workspace = role_response("/workspace", dir, snap, params, cluster_page())
        .await
        .expect("workspace mut_static");
    let audit = audit_incomplete(&workspace).expect("audit_incomplete");
    assert!(
        audit["scope"]
            .as_str()
            .unwrap()
            .starts_with("the workspace ("),
        "{audit:#}"
    );
    assert_eq!(
        audit["actions"][0], "set scope.crate_name to read one crate",
        "{audit:#}"
    );

    // A bad parameter is a request error, not an internal error.
    let error = run(StructuralRole::MissingDocs, "no_such_crate")
        .await
        .expect_err("unknown crate");
    assert_eq!(
        error.code,
        rmcp::model::ErrorCode::INVALID_PARAMS,
        "{error:?}"
    );
}

/// Step 7 (output-7): the role filter of an audit role changes the rows and the uncertainties
/// that it reads.
#[tokio::test]
async fn the_role_filter_of_an_audit_role_changes_what_it_reads() {
    use rmc_tools_test_support::role_fixture::RoleFixture;
    let fixture = RoleFixture::new("s7-audit-role-filter");
    let snap = &fixture.snapshot;
    let dir = Path::new("/workspace");
    let docs = |skip_tests: Option<bool>| {
        let mut params = role_params(StructuralRole::MissingDocs, "app");
        params.skip_tests = skip_tests;
        role_response("/workspace", dir, snap, params, cluster_page())
    };
    let production = docs(None).await.expect("production missing_docs");
    let with_tests = docs(Some(false))
        .await
        .expect("missing_docs with test code");
    let production_rows = row_names(&production);
    let test_rows = row_names(&with_tests);
    assert!(
        production_rows.contains(&"app::prod".to_string()),
        "{production:#?}"
    );
    assert!(
        !production_rows.iter().any(|name| name.contains("helper")),
        "{production:#?}"
    );
    assert!(
        test_rows.iter().any(|name| name.contains("path_helper")),
        "{with_tests:#?}"
    );
    let count = |response: &DiscoverResponse| {
        audit_incomplete(response).map_or(0, |audit| audit["uncertainty_count"].as_u64().unwrap())
    };
    assert!(
        count(&with_tests) >= count(&production),
        "{production:#?} {with_tests:#?}"
    );
    let skipped = production
        .diagnostics
        .iter()
        .find_map(|diagnostic| match diagnostic {
            DiscoverDiagnostic::RoleFilter {
                skipped_files_by_role,
                ..
            } => Some(*skipped_files_by_role),
            _ => None,
        });
    assert_eq!(
        skipped.map(|skipped| skipped.test),
        Some(1),
        "{production:#?}"
    );
}

#[test]
fn the_consumer_filter_names_the_uses_that_it_did_not_count() {
    let kinds = BTreeSet::from(["bin".to_string(), "lib".to_string()]);
    let rows = [
        BTreeMap::from([("test".to_string(), 2)]),
        BTreeMap::new(),
        BTreeMap::from([("test".to_string(), 1), ("example".to_string(), 3)]),
    ];
    let summary = consumer_filter_summary(&kinds, rows.iter());
    assert_eq!(
        summary,
        serde_json::json!({
            "consumer_target_kinds": ["bin", "lib"],
            "test_code_counts": false,
            "rows_dead_only_by_filter": 2,
            "dropped_consumer_uses": {"example": 3, "test": 3},
        })
    );
    // No dropped use: no `dropped_consumer_uses` block.
    let none = consumer_filter_summary(&kinds, [BTreeMap::new()].iter());
    assert_eq!(none["rows_dead_only_by_filter"], 0);
    assert!(none.get("dropped_consumer_uses").is_none(), "{none:#}");
    // On-point slice 5 (defect `06 I-2`): without a filter the block says that every kind counts,
    // test code too.
    let all = consumer_filter_summary(&BTreeSet::new(), rows.iter());
    assert_eq!(
        all,
        serde_json::json!({ "consumer_target_kinds": "all", "test_code_counts": true })
    );
}

/// Output-9 step 5: `skipped_files_by_role` counts workspace source files. The stored text of a
/// macro expansion is a source fact too, but it is no file of the workspace: the message names
/// those outputs apart, and the file count stays the count of real files.
#[test]
fn the_skipped_file_count_leaves_out_stored_expansions() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = 'app'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("src/lib.rs", "pub fn app() {}\n"),
        (
            "tests/it.rs",
            "macro_rules! make {\n    () => {\n        fn generated() {}\n    };\n}\nmake!();\n#[test]\nfn works() { generated(); }\n",
        ),
    ];
    let fixture =
        rmc_graph_build::WorkspaceFixture::new("skipped-expansions", FILES).expect("write fixture");
    fixture
        .build(
            rmc_graph_build::BuildOptions {
                force_rebuild: true,
                ..rmc_graph_build::BuildOptions::legacy_cargo()
            },
            rmc_graph_build::FixturePolicy::Production,
        )
        .expect("build and publish the fixture");
    let snap = fixture.snapshot().expect("open the snapshot");
    let filter = rmc_graph_roles::RoleFilter::default();
    let admitted = admitted_compilation_ids(&snap, filter).expect("admitted compilations");
    let diagnostic = scan_role_filter_diagnostic(
        &snap,
        None,
        filter,
        &admitted,
        StructuralRole::UnboundedChannel,
    )
    .expect("role filter diagnostic");
    let Some(DiscoverDiagnostic::RoleFilter {
        skipped_files_by_role,
        message,
        ..
    }) = diagnostic
    else {
        panic!("a role_filter diagnostic: {diagnostic:?}");
    };
    assert_eq!(skipped_files_by_role.test, 1, "{message}");
    assert!(
        message.contains("stored macro expansion outputs"),
        "{message}"
    );
}

#[tokio::test]
async fn function_body_pattern_skips_inline_cfg_test_by_default_and_reports_role_filter() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[package]\nname = 'inline_mod'\nversion = '0.1.0'\nedition = '2021'\n[features]\nextra = []\n",
        ),
        (
            "src/lib.rs",
            "pub fn prod() { let _ = Some(1).unwrap(); }\n\
             #[cfg(not(test))]\npub fn prod_only() { let _ = Some(2).expect(\"keep\"); }\n\
             #[cfg(test)]\nmod tests { #[test] fn unit() { let _ = Some(3).unwrap(); } }\n\
             #[test]\nfn standalone() { let _ = Some(4).expect(\"skip\"); }\n\
             #[cfg(all(test, feature = \"extra\"))]\nfn gated() { let _ = Some(5).unwrap(); }\n",
        ),
    ];
    let fixture = rmc_graph_build::WorkspaceFixture::new("inline-cfg-test-gap01", FILES).unwrap();
    let snap = fixture
        .publish(&fixture.declaration_graph().unwrap())
        .unwrap();
    let dir = fixture.root().display().to_string();
    let run = |include_tests| {
        let mut params = role_params(StructuralRole::FunctionBodyPattern, "inline_mod");
        params.patterns = Some(vec![
            crate::params::FunctionBodyPattern::Unwrap,
            crate::params::FunctionBodyPattern::Expect,
        ]);
        params.include_tests = include_tests;
        role_response(&dir, fixture.root(), &snap, params, cluster_page())
    };
    let default_resp = run(None).await.unwrap();
    assert_eq!(
        row_names(&default_resp),
        vec!["inline_mod::prod", "inline_mod::prod_only"]
    );
    assert!(default_resp.diagnostics.iter().any(|d| matches!(
        d,
        DiscoverDiagnostic::RoleFilter {
            unit: Some("test_items"),
            excluded_by_role,
            ..
        } if excluded_by_role.test >= 2
    )));
    let with_tests = run(Some(true)).await.unwrap();
    assert_eq!(with_tests.candidates.len(), 5, "{with_tests:#?}");
    assert!(
        with_tests
            .diagnostics
            .iter()
            .all(|d| !matches!(d, DiscoverDiagnostic::RoleFilter { .. }))
    );
}

/// End-to-end tests of the audits on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`). `structural` serves every audit role; the
/// audits themselves are in `rmc-graph-audits`.
mod on_point {
    use crate::params::{DiscoverParams, DiscoverRequest};
    use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
    use rmc_tools_test_support::on_point_fixture::{on_point, v2_flat_json};
    use serde_json::{Value, json};

    /// One `discover` call on the shared fixture: the wire `request` object, run through the
    /// mode handlers of this crate as `rmc-tools-discover/src/discover.rs` runs them.
    fn discover(request: Value) -> Value {
        discover_args(json!({ "request": request }))
    }

    fn discover_args(mut arguments: Value) -> Value {
        let fixture = on_point();
        arguments["workspace"] = json!(fixture.directory());
        let params: DiscoverParams = match serde_json::from_value(arguments) {
            Ok(params) => params,
            Err(error) => {
                return json!({ "error": { "code": -32602, "message": error.to_string() } });
            }
        };
        let directory = fixture.directory();
        let backend = resolve_embedding_backend_for_mcp(None, fixture.root()).expect("backend");
        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let guard = fixture.guard();
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        let page = crate::response::list_page(&params.pagination);
        let response = match params.request {
            DiscoverRequest::Structural(params) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(super::structural(
                    &directory,
                    fixture.root(),
                    &readiness,
                    params,
                    page,
                )),
            other => panic!("not a structural request: {other:?}"),
        };
        v2_flat_json(response.and_then(|mut response| {
            crate::discover::response::finalize_response(&mut response, std::time::Instant::now());
            crate::response::json_result_with_lines(&response, readiness.snapshot)
        }))
    }

    fn structural(params: Value) -> Value {
        discover(json!({ "mode": "structural", "params": params }))
    }

    fn rows(response: &Value) -> Vec<Value> {
        response["candidates"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn names(response: &Value) -> Vec<String> {
        rows(response)
            .iter()
            .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
            .collect()
    }

    /// The text of a response without its coverage block, to search for a stated rule.
    fn said(response: &Value) -> String {
        let mut response = response.clone();
        if let Some(summary) = response["summary"].as_object_mut() {
            summary.remove("coverage");
        }
        response["candidates"] = Value::Null;
        response.to_string().to_lowercase()
    }

    fn channel_lines(response: &Value) -> Vec<i64> {
        rows(response)
            .iter()
            .filter(|row| row["file"] == "crates/agent/src/turn/streaming.rs")
            .filter_map(|row| row["line_start"].as_i64())
            .collect()
    }

    #[test]
    fn positive_dead_pub_lists_the_truly_unused_type() {
        let response =
            structural(json!({ "role": "dead_pub", "scope": { "crate_name": "transport" } }));
        assert!(
            names(&response)
                .iter()
                .any(|name| name == "transport::UiCommands"),
            "{response:#}"
        );
    }

    #[test]
    fn positive_unbounded_channel_finds_a_fully_written_path() {
        let response = structural(json!({
            "role": "unbounded_channel", "include_bounded": true, "scope": { "crate_name": "agent" }
        }));
        assert!(channel_lines(&response).contains(&49), "{response:#}");
    }

    #[test]
    fn defect_06_i_1_unbounded_channel_follows_use_imports() {
        // streaming.rs:46-49: mpsc::channel, oneshot::channel and mpsc::unbounded_channel after a
        // `use`, then one fully written tokio::sync::mpsc::unbounded_channel.
        let response = structural(json!({
            "role": "unbounded_channel", "include_bounded": true, "scope": { "crate_name": "agent" }
        }));
        let lines = channel_lines(&response);
        for line in [46, 47, 48, 49] {
            assert!(lines.contains(&line), "line {line}: {lines:?}");
        }
    }

    #[test]
    fn defect_06_i_2_dead_pub_says_whether_test_code_counts() {
        // transport::LoopbackProbe is used only by agent's test code.
        let response =
            structural(json!({ "role": "dead_pub", "scope": { "crate_name": "transport" } }));
        assert!(
            said(&response).contains("consumer"),
            "the response says which code counts as a consumer: {response:#}"
        );
    }

    #[test]
    fn defect_06_i_4_missing_docs_names_its_kinds_and_what_it_withheld() {
        // PermissionMode, its 3 variants and its 2 methods have no docs.
        let response =
            structural(json!({ "role": "missing_docs", "scope": { "crate_name": "transport" } }));
        let rows = names(&response);
        let methods = ["is_strict", "label"]
            .iter()
            .all(|name| rows.contains(&format!("transport::PermissionMode::{name}")));
        let text = said(&response);
        let explained = text.contains("withheld") && text.contains("method");
        assert!(
            methods || explained,
            "rows for the undocumented methods, or the audited kinds and a withheld count: {response:#}"
        );
    }

    #[test]
    fn defect_06_i_6_unsafe_finds_a_block_inside_a_macro_argument() {
        // coord-tools/tests/tool_tests.rs:16 is `assert_eq!(unsafe { .. }, ..)`, with a SAFETY
        // comment on the line above.
        let response = structural(json!({
            "role": "unsafe", "scope": { "crate_name": "coord_tools" }, "include_tests": true
        }));
        let row = rows(&response).into_iter().find(|row| {
            row["file"] == "crates/coord-tools/tests/tool_tests.rs" && row["line_start"] == 16
        });
        let row = row.unwrap_or_else(|| panic!("the block in assert_eq! is a row: {response:#}"));
        assert!(
            row.to_string().contains("\"has_safety_comment\":true"),
            "{row:#}"
        );
    }

    #[test]
    fn defect_06_i_11_a_manual_debug_impl_satisfies_the_required_derive() {
        let response = structural(json!({
            "role": "missing_required_derive",
            "scope": { "crate_name": "coord_tools" },
            "required_derives": ["Debug"],
        }));
        assert!(
            !names(&response)
                .iter()
                .any(|name| name == "coord_tools::tool::ApiKey"),
            "ApiKey has a manual impl Debug: {response:#}"
        );
    }

    /// On-point slice 5 (defect `06 I-8`): a scan scoped to a crate counts that crate's files that
    /// the role filter reads, not the workspace's (coord_tools has 5 files in src, and its unit
    /// tests are a sixth file of its `cfg(test)` build).
    #[test]
    fn defect_06_i_8_a_scoped_scan_counts_the_files_of_its_crate() {
        let estimate = |params: serde_json::Value| {
            structural(params)["work"]["estimated_scan_items"]
                .as_u64()
                .unwrap_or_default()
        };
        let scoped = estimate(json!({
            "role": "unsafe", "estimate_only": true, "scope": { "crate_name": "coord_tools" }
        }));
        let with_tests = estimate(json!({
            "role": "unsafe", "estimate_only": true, "include_tests": true,
            "scope": { "crate_name": "coord_tools" }
        }));
        let workspace = estimate(json!({ "role": "unsafe", "estimate_only": true }));
        assert_eq!(scoped, 5, "coord_tools src files");
        assert_eq!(with_tests, 6, "plus tests/tool_tests.rs");
        assert!(workspace > with_tests, "{workspace}");
    }

    /// On-point slice 5 (defect `06 I-9`): a refused scan says how to scan.
    #[test]
    fn defect_06_i_9_a_refused_scan_says_how_to_scan() {
        let response = structural(json!({
            "role": "unsafe", "max_scan_items": 1, "scope": { "crate_name": "coord_tools" }
        }));
        assert_eq!(response["work"]["scan"], "refused", "{response:#}");
        let warning = response["diagnostics"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == "cost_warning"))
            .unwrap_or_else(|| panic!("a cost_warning: {response:#}"))
            .clone();
        assert_eq!(warning["cap"]["name"], "max_scan_items", "{warning:#}");
        assert_eq!(warning["cap"]["matched"], 5, "{warning:#}");
        assert!(
            warning["actions"].to_string().contains("max_scan_items"),
            "{warning:#}"
        );
    }

    /// On-point slice 5 (defect `06 I-5`): a block's SAFETY comment is the comment block
    /// directly above its line (tool_tests.rs:15 for the block at :16).
    #[test]
    fn defect_06_i_5_a_safety_comment_belongs_to_the_line_below_it() {
        let response = structural(json!({
            "role": "unsafe", "scope": { "crate_name": "coord_tools" }, "include_tests": true
        }));
        let rows = rows(&response);
        let row = rows
            .iter()
            .find(|row| row["line_start"] == 16)
            .unwrap_or_else(|| panic!("{response:#}"));
        assert_eq!(row["details"]["has_safety_comment"], true, "{row:#}");
    }

    /// On-point slice 5 (4b's question): a built-in derive header is an output of trait impls
    /// only, so it is no uncertainty of `missing_docs` or `missing_required_derive`.
    #[test]
    fn positive_a_derive_header_is_no_uncertainty_of_the_item_audits() {
        // The `unsafe` scan keeps the derive headers of crate config as uncertain outputs.
        let unsafe_scan =
            structural(json!({ "role": "unsafe", "scope": { "crate_name": "config" } }));
        assert!(
            unsafe_scan["summary"]
                .to_string()
                .contains("expansion_output_incomplete"),
            "the fixture has uncertain derive outputs: {unsafe_scan:#}"
        );
        for role in ["missing_docs", "missing_required_derive"] {
            let response = structural(json!({ "role": role, "scope": { "crate_name": "config" } }));
            let said = response["diagnostics"].to_string();
            assert!(
                !said.contains("expansion_output_incomplete"),
                "{role}: {response:#}"
            );
        }
    }

    #[test]
    fn issue_10_dead_pub_missing_scope_hints_crate_name_and_dead_pub_report_fix() {
        let err = &structural(json!({ "role": "dead_pub" }))["error"];
        assert_eq!(err["code"], -32602, "{err:#}");
        assert_eq!(err["data"]["kind"], "missing_field", "{err:#}");
        assert_eq!(
            err["data"]["field"], "request.params.scope.crate_name",
            "{err:#}"
        );
        let message = err["message"].as_str().expect("error message");
        for needle in ["scope.crate_name", "structural_summary", "dead_pub_report"] {
            assert!(
                message.contains(needle),
                "missing `{needle}` in error message: {message}"
            );
        }
        let fix = &err["data"]["fix"];
        assert!(
            rmc_tools_params_request::fix_parses("discover", fix),
            "fix must parse as discover request: {fix:#}"
        );
        assert_eq!(fix["tool"], "discover", "{fix:#}");
        assert_eq!(
            fix["arguments"]["request"],
            json!({ "mode": "structural_summary", "params": { "role": "dead_pub_report" } }),
            "{fix:#}"
        );

        let scoped_err = &structural(json!({
            "role": "dead_pub",
            "scope": { "module": "transport::wire" },
            "include_tests": true,
        }))["error"];
        let scoped_fix = &scoped_err["data"]["fix"];
        assert!(rmc_tools_params_request::fix_parses("discover", scoped_fix));
        assert_eq!(
            scoped_fix["arguments"]["request"]["params"],
            json!({
                "role": "dead_pub_report",
                "scope": { "module": "transport::wire" },
                "include_tests": true,
            }),
            "{scoped_fix:#}"
        );
    }

    #[test]
    fn dead_pub_summary_true_returns_compact_candidates() {
        let req = json!({
            "mode": "structural",
            "params": {
                "role": "dead_pub",
                "scope": { "crate_name": "transport" },
                "consumer_target_kinds": ["lib"],
            }
        });
        let full = discover_args(json!({ "request": req, "summary": false }));
        let compact = discover_args(json!({ "request": req, "summary": true }));
        let (full_rows, compact_rows) = (rows(&full), rows(&compact));
        assert!(!compact_rows.is_empty());
        assert_eq!(compact_rows.len(), full_rows.len());
        assert_eq!(compact["page"]["returned"], compact_rows.len());
        assert_eq!(compact["page"]["total"], full["page"]["total"]);
        assert_eq!(compact["page"]["summary"], true);
        assert!(full_rows.iter().any(|r| r.get("details").is_some()));
        assert!(compact_rows.iter().all(|r| r.get("details").is_none()));
    }
}

#[tokio::test]
async fn issue_23_structural_audits_promote_item_kind_and_visibility_top_level() {
    use rmc_tools_discover_model::discover::candidates::fill_row_declarations;
    use rmc_tools_discover_model::discover::response::finalize_response;
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    let fixture = DeclarationsFixture::single_crate(
        "issue-23-structural",
        "audit_top",
        &[(
            "src/lib.rs",
            "pub struct UndocPub;\n\
             pub(crate) struct CrateOnly;\n\
             struct PrivOnly;\n\
             pub static mut COUNTER: u32 = 0;\n\
             pub fn rec() { rec(); }\n\
             mod inner { #[allow(non_snake_case)] pub fn DualName() {} }\n\
             pub use inner::DualName;\n\
             pub type DualName = u32;\n",
        )],
    );
    let snap = &fixture.snapshot;
    let dir = fixture.root().display().to_string();
    let run = |params: StructuralParams| async {
        let mut resp = role_response(&dir, fixture.root(), snap, params, cluster_page())
            .await
            .unwrap();
        fill_row_declarations(snap, true, &mut resp.candidates);
        finalize_response(&mut resp, std::time::Instant::now());
        resp.candidates
            .iter()
            .map(|c| serde_json::to_value(c).unwrap())
            .collect::<Vec<_>>()
    };

    // missing_docs: top-level kind/visibility, no `node_kind`, no `details`.
    let docs_rows = run(role_params(StructuralRole::MissingDocs, "audit_top")).await;
    let undoc = docs_rows
        .iter()
        .find(|r| r["qualified_name"] == "audit_top::UndocPub")
        .expect("UndocPub row");
    assert_eq!(undoc["item_kind"], "struct", "{undoc:#}");
    assert_eq!(undoc["visibility"], "pub", "{undoc:#}");
    assert!(undoc.get("node_kind").is_none(), "{undoc:#}");
    assert!(undoc.get("details").is_none(), "{undoc:#}");

    // missing_required_derive(pub_only=false): exact visibility, lean details.
    let mut derive_params = role_params(StructuralRole::MissingRequiredDerive, "audit_top");
    derive_params.pub_only = Some(false);
    let derive_rows = run(derive_params).await;
    let vis_by_name: BTreeMap<&str, &str> = derive_rows
        .iter()
        .map(|r| {
            assert_eq!(r["item_kind"], "struct", "{r:#}");
            assert!(r.get("node_kind").is_none(), "{r:#}");
            let details = r["details"].as_object().expect("derive details");
            assert!(details.get("item_kind").is_none(), "{r:#}");
            assert!(details.get("visibility").is_none(), "{r:#}");
            assert_eq!(details["missing_derives"], serde_json::json!(["Debug"]));
            (
                r["qualified_name"].as_str().unwrap(),
                r["visibility"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        vis_by_name,
        BTreeMap::from([
            ("audit_top::CrateOnly", "pub(crate)"),
            ("audit_top::PrivOnly", "private"),
            ("audit_top::UndocPub", "pub"),
        ])
    );

    // mut_static + recursion: top-level `item_kind`, no `node_kind`.
    let static_rows = run(role_params(StructuralRole::MutStatic, "audit_top")).await;
    assert_eq!(static_rows[0]["item_kind"], "static", "{static_rows:#?}");
    assert!(static_rows[0].get("node_kind").is_none());

    let rec_rows = run(role_params(StructuralRole::Recursion, "audit_top")).await;
    assert_eq!(rec_rows[0]["item_kind"], "function", "{rec_rows:#?}");
    assert!(rec_rows[0].get("node_kind").is_none());

    let alias_rows = run(role_params(StructuralRole::PubUsePubType, "audit_top")).await;
    assert_eq!(alias_rows[0]["item_kind"], "type_alias", "{alias_rows:#?}");
    assert!(alias_rows[0].get("node_kind").is_none());
}
