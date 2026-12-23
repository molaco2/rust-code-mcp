//! Step 4a (output-7): `lookup` applies the role filter (production code by default), and the
//! `list_contents` kind filter also governs the module rows.

use super::*;
use crate::discover::DiscoverDiagnostic;
use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
use rmc_tools_test_support::role_fixture::RoleFixture;

fn page() -> ListPage {
    ListPage {
        offset: 0,
        limit: 50,
        summary: true,
    }
}

fn lookup(
    fixture: &RoleFixture,
    name: &str,
    fuzzy: bool,
    include_tests: Option<bool>,
) -> DiscoverResponse {
    let params = crate::params::LookupParams {
        name: name.to_string(),
        fuzzy,
        scope: None,
        kind: None,
        min_score: None,
        include_tests,
        include_examples: None,
    };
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

fn names(response: &DiscoverResponse) -> Vec<String> {
    response
        .candidates
        .iter()
        .filter_map(|candidate| candidate.qualified_name.clone())
        .collect()
}

fn role_filter(response: &DiscoverResponse) -> Option<serde_json::Value> {
    response
        .diagnostics
        .iter()
        .find(|diagnostic| matches!(diagnostic, DiscoverDiagnostic::RoleFilter { .. }))
        .map(|diagnostic| serde_json::to_value(diagnostic).expect("diagnostic json"))
}

#[test]
fn lookup_keeps_production_code_by_default() {
    let fixture = RoleFixture::new("lookup-roles");
    // A test-only function: the role filter removes it and says so.
    let hidden = lookup(&fixture, "app::tests::helper", false, None);
    assert!(hidden.candidates.is_empty(), "{hidden:#?}");
    let filter = role_filter(&hidden).expect("role_filter diagnostic");
    assert_eq!(filter["mode"], "lookup", "{filter:#}");
    assert_eq!(filter["excluded_by_role"]["test"], 1, "{filter:#}");
    // With test code, it is a row.
    let shown = lookup(&fixture, "app::tests::helper", false, Some(true));
    assert_eq!(names(&shown), ["app::tests::helper"], "{shown:#?}");
    // Production code stays by default.
    assert_eq!(
        names(&lookup(&fixture, "app::prod", false, None)),
        ["app::prod"]
    );
    // Every `helper` of the fixture is test or example code.
    let fuzzy = lookup(&fixture, "helper", true, None);
    assert!(names(&fuzzy).is_empty(), "{fuzzy:#?}");
    assert!(role_filter(&fuzzy).is_some(), "{fuzzy:#?}");
    let fuzzy_tests = names(&lookup(&fixture, "helper", true, Some(true)));
    for name in [
        "app::tests::helper",
        "app::x::path_helper",
        "it::integration_helper",
    ] {
        assert!(
            fuzzy_tests.iter().any(|row| row == name),
            "{name}: {fuzzy_tests:?}"
        );
    }
    assert!(
        !fuzzy_tests.iter().any(|row| row == "b::bench_helper"),
        "examples need include_examples: {fuzzy_tests:?}"
    );
    // A crate that holds only test code: the miss names the role filter.
    let it = lookup(&fixture, "it::absent", false, None);
    assert!(it.candidates.is_empty(), "{it:#?}");
    assert!(
        it.diagnostics.iter().any(|diagnostic| matches!(
            diagnostic,
            DiscoverDiagnostic::LookupMiss {
                reason: "outside_role_filter",
                ..
            }
        )),
        "{it:#?}"
    );
}

#[test]
fn the_kind_filter_of_list_contents_governs_module_rows() {
    let fixture = DeclarationsFixture::new("list-kinds");
    let directory = fixture.root().display().to_string();
    let list = |value: serde_json::Value| {
        let params: ListContentsParams =
            serde_json::from_value(value).expect("list_contents params");
        let response =
            list_contents_in_snapshot(&directory, &fixture.snapshot, params, page(), false)
                .expect("list_contents");
        let mut rows = names(&response);
        rows.sort();
        rows
    };
    let target = serde_json::json!({ "qualified_name": "app" });
    // A kind list without `module`: the walk goes into the modules, but returns no module row.
    assert_eq!(
        list(
            serde_json::json!({ "target": target, "recursive": true, "item_kinds": ["function"] })
        ),
        ["app::clean::present", "app::dropped::kept"]
    );
    // `module` in the list, or an explicit include_modules, gives the module rows.
    let with_modules = [
        "app::clean",
        "app::clean::present",
        "app::dropped",
        "app::dropped::kept",
    ];
    assert_eq!(
        list(serde_json::json!({
            "target": target, "recursive": true, "item_kinds": ["function", "module"]
        })),
        with_modules
    );
    assert_eq!(
        list(serde_json::json!({
            "target": target, "recursive": true, "item_kinds": ["fn"], "include_modules": true
        })),
        with_modules
    );
    // No kind list: every row, modules too.
    assert_eq!(
        list(serde_json::json!({ "target": target, "recursive": true })),
        with_modules
    );
    // Only modules.
    assert_eq!(
        list(serde_json::json!({ "target": target, "recursive": true, "item_kinds": ["module"] })),
        ["app::clean", "app::dropped"]
    );
}

fn by_attribute(
    fixture: &RoleFixture,
    pattern: &str,
    include_tests: Option<bool>,
) -> DiscoverResponse {
    let params = ByAttributeParams {
        pattern: pattern.to_string(),
        scope: DiscoverScope {
            crate_name: Some("app".to_string()),
            module: None,
        },
        include_doc_matches: None,
        include_tests,
        include_examples: None,
    };
    let directory = fixture.root().display().to_string();
    by_attribute_in_snapshot(&directory, &fixture.snapshot, params, page()).expect("by_attribute")
}

#[test]
fn by_attribute_reads_the_cfg_test_copy_under_the_role_filter() {
    let fixture = RoleFixture::new("by-attribute-roles");
    // `#[test] fn t` exists only in the `cfg(test)` copy of `app`: the role filter removes it
    // by default and counts it.
    let hidden = by_attribute(&fixture, "test", None);
    assert!(
        !names(&hidden).iter().any(|name| name == "app::t"),
        "{hidden:#?}"
    );
    let filter = role_filter(&hidden).expect("role_filter diagnostic");
    assert_eq!(filter["mode"], "by_attribute", "{filter:#}");
    assert!(
        filter["excluded_by_role"]["test"].as_u64() >= Some(1),
        "{filter:#}"
    );
    // With test code, the copy is read and the test function is a row.
    let shown = by_attribute(&fixture, "test", Some(true));
    assert!(
        names(&shown).iter().any(|name| name == "app::t"),
        "{shown:#?}"
    );
    // An item that the lib and its copy both hold is one row.
    assert_eq!(
        names(&by_attribute(&fixture, "cfg_attr", Some(true))),
        ["app::u"]
    );
    // Field attributes are not stored: the response says so.
    assert!(
        shown.diagnostics.iter().any(|diagnostic| matches!(
            diagnostic,
            DiscoverDiagnostic::NotScanned {
                what: "struct_field_attributes",
                ..
            }
        )),
        "{shown:#?}"
    );
}

/// output-9 step 2: an exact name that the graph holds, but that the role filter removes, is no
/// dropped declaration. The miss names the item and its role, gives the request that shows it,
/// and does not say that the build dropped a declaration.
#[test]
fn a_lookup_miss_from_the_role_filter_names_the_item() {
    use rmc_tools_common::wire_shape::StatusFacts;
    use rmc_tools_discover_model::discover::response::compute_response_facts;
    let fixture = RoleFixture::new("lookup-role-miss");
    let hidden = lookup(&fixture, "app::tests::helper", false, None);
    assert!(hidden.candidates.is_empty(), "{hidden:#?}");
    let miss = hidden
        .diagnostics
        .iter()
        .find_map(|diagnostic| match diagnostic {
            DiscoverDiagnostic::LookupMiss {
                reason: "outside_role_filter",
                next_step,
                message,
            } => Some((next_step.clone(), message.clone())),
            _ => None,
        })
        .expect("an outside_role_filter miss");
    assert!(miss.1.contains("`app::tests::helper` (test"), "{}", miss.1);
    assert!(miss.1.contains("include_tests=true"), "{}", miss.1);
    assert!(!miss.1.contains("dropped"), "{}", miss.1);
    assert_eq!(
        miss.0["arguments"]["request"]["params"]["name"],
        "app::tests::helper"
    );
    assert_eq!(
        miss.0["arguments"]["request"]["params"]["include_tests"],
        true
    );
    assert!(
        !hidden.diagnostics.iter().any(|diagnostic| matches!(
            diagnostic,
            DiscoverDiagnostic::DeclarationsIncomplete { .. }
        )),
        "{hidden:#?}"
    );
    // The name exists, so the role-filtered result is proved: nothing that the filter admits
    // has it.
    assert_eq!(
        compute_response_facts(&hidden),
        StatusFacts::of_word("empty")
    );
}

#[test]
fn by_signature_and_list_contents_apply_role_filter_and_module_scope() {
    let fixture = RoleFixture::new("sig-list-roles");
    let directory = fixture.root().display().to_string();

    // by_signature defaults to production-only and excludes #[cfg(test)] / #[test] functions.
    let sig_prod = by_signature_in_snapshot(
        &directory,
        &fixture.snapshot,
        BySignatureParams {
            scope: DiscoverScope {
                crate_name: Some("app".to_string()),
                module: None,
            },
            min_param_count: None,
            has_param_type: None,
            returns_type_pattern: None,
            is_async: None,
            self_kind: None,
            include_tests: None,
            include_examples: None,
        },
        page(),
        false,
    )
    .expect("by_signature prod");
    let prod_names = names(&sig_prod);
    assert!(
        !prod_names
            .iter()
            .any(|n| n == "app::t" || n == "app::tests::helper"),
        "{prod_names:?}"
    );
    let diag = role_filter(&sig_prod).expect("role_filter diagnostic");
    assert_eq!(diag["mode"], "by_signature");
    assert!(diag["excluded_by_role"]["test"].as_u64() >= Some(1));

    // With include_tests=true, test functions appear.
    let sig_all = by_signature_in_snapshot(
        &directory,
        &fixture.snapshot,
        BySignatureParams {
            scope: DiscoverScope {
                crate_name: Some("app".to_string()),
                module: None,
            },
            min_param_count: None,
            has_param_type: None,
            returns_type_pattern: None,
            is_async: None,
            self_kind: None,
            include_tests: Some(true),
            include_examples: None,
        },
        page(),
        false,
    )
    .expect("by_signature all");
    let all_names = names(&sig_all);
    assert!(all_names.iter().any(|n| n == "app::t"), "{all_names:?}");

    // by_signature honors scope.module.
    let sig_mod = by_signature_in_snapshot(
        &directory,
        &fixture.snapshot,
        BySignatureParams {
            scope: DiscoverScope {
                crate_name: Some("app".to_string()),
                module: Some("app::tests".to_string()),
            },
            min_param_count: None,
            has_param_type: None,
            returns_type_pattern: None,
            is_async: None,
            self_kind: None,
            include_tests: Some(true),
            include_examples: None,
        },
        page(),
        false,
    )
    .expect("by_signature module scoped");
    let mod_names = names(&sig_mod);
    assert!(
        mod_names.iter().any(|n| n == "app::tests::helper"),
        "{mod_names:?}"
    );
    assert!(
        !mod_names.iter().any(|n| n == "app::t"),
        "outside scope.module leaked: {mod_names:?}"
    );

    // by_attribute honors scope.module.
    let attr_mod = by_attribute_in_snapshot(
        &directory,
        &fixture.snapshot,
        ByAttributeParams {
            pattern: "test".to_string(),
            scope: DiscoverScope {
                crate_name: Some("app".to_string()),
                module: Some("app::tests".to_string()),
            },
            include_doc_matches: None,
            include_tests: Some(true),
            include_examples: None,
        },
        page(),
    )
    .expect("by_attribute module scoped");
    assert!(
        !names(&attr_mod).iter().any(|n| n == "app::t"),
        "app::t is in root module, not app::tests: {:?}",
        names(&attr_mod)
    );

    // list_contents defaults to production-only and includes cfg(test) items only with include_tests=true.
    let list_prod = list_contents_in_snapshot(
        &directory,
        &fixture.snapshot,
        ListContentsParams {
            target: Some(NavigationTargetParams {
                qualified_name: Some("app".to_string()),
                ..Default::default()
            }),
            scope: None,
            format: None,
            max_bytes: None,
            item_kinds: None,
            pub_only: None,
            include_modules: Some(true),
            recursive: Some(true),
            max_depth: None,
            include_tests: None,
            include_examples: None,
        },
        page(),
        false,
    )
    .expect("list_contents prod");
    assert!(
        !names(&list_prod)
            .iter()
            .any(|n| n == "app::t" || n == "app::tests::helper"),
        "{:?}",
        names(&list_prod)
    );
    assert!(
        role_filter(&list_prod).is_some(),
        "list_contents should emit role_filter diagnostic"
    );

    let list_tests = list_contents_in_snapshot(
        &directory,
        &fixture.snapshot,
        ListContentsParams {
            target: Some(NavigationTargetParams {
                qualified_name: Some("app".to_string()),
                ..Default::default()
            }),
            scope: None,
            format: None,
            max_bytes: None,
            item_kinds: None,
            pub_only: None,
            include_modules: Some(true),
            recursive: Some(true),
            max_depth: None,
            include_tests: Some(true),
            include_examples: None,
        },
        page(),
        false,
    )
    .expect("list_contents with tests");
    assert!(
        names(&list_tests)
            .iter()
            .any(|n| n == "app::t" || n == "app::tests::helper"),
        "{:?}",
        names(&list_tests)
    );
}

#[test]
fn list_contents_with_lib_node_id_does_not_leak_sibling_bin_items() {
    let fixture = DeclarationsFixture::with_files(
        "list-contents-dual-lib-bin",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"dual_pkg\"]\nresolver = \"2\"\n",
            ),
            (
                "dual_pkg/Cargo.toml",
                "[package]\nname = \"dual_pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "dual_pkg/src/lib.rs",
                "pub struct LibOnlyStruct;\npub fn lib_only_fn() {}\n",
            ),
            (
                "dual_pkg/src/main.rs",
                "pub struct BinOnlyStruct;\nfn main() { let _ = BinOnlyStruct; }\n",
            ),
        ],
    );
    let directory = fixture.root().display().to_string();
    let crates = fixture
        .snapshot
        .lookup_all_by_qualified_name("dual_pkg")
        .expect("lookup dual_pkg");
    let lib_id = crates
        .iter()
        .find_map(|(id, node)| {
            (node.kind == NodeKind::Crate && node.crate_target_kind.as_deref() == Some("lib"))
                .then_some(*id)
        })
        .expect("lib crate node");
    let bin_id = crates
        .iter()
        .find_map(|(id, node)| {
            (node.kind == NodeKind::Crate && node.crate_target_kind.as_deref() == Some("bin"))
                .then_some(*id)
        })
        .expect("bin crate node");

    let list_lib = list_contents_in_snapshot(
        &directory,
        &fixture.snapshot,
        ListContentsParams {
            target: Some(NavigationTargetParams {
                node_id: Some(lib_id.to_hex()),
                ..NavigationTargetParams::default()
            }),
            scope: None,
            format: None,
            max_bytes: None,
            item_kinds: None,
            pub_only: None,
            include_modules: None,
            recursive: Some(true),
            max_depth: None,
            include_tests: None,
            include_examples: None,
        },
        page(),
        false,
    )
    .expect("list lib contents");
    let lib_names = names(&list_lib);
    assert!(
        lib_names.iter().any(|n| n == "dual_pkg::LibOnlyStruct"),
        "expected LibOnlyStruct in lib listing: {lib_names:?}"
    );
    assert!(
        !lib_names.iter().any(|n| n.contains("BinOnlyStruct")),
        "lib node_id must NOT leak sibling bin items: {lib_names:?}"
    );

    let list_bin = list_contents_in_snapshot(
        &directory,
        &fixture.snapshot,
        ListContentsParams {
            target: Some(NavigationTargetParams {
                node_id: Some(bin_id.to_hex()),
                ..NavigationTargetParams::default()
            }),
            scope: None,
            format: None,
            max_bytes: None,
            item_kinds: None,
            pub_only: None,
            include_modules: None,
            recursive: Some(true),
            max_depth: None,
            include_tests: None,
            include_examples: None,
        },
        page(),
        false,
    )
    .expect("list bin contents");
    let bin_names = names(&list_bin);
    assert!(
        bin_names.iter().any(|n| n == "dual_pkg::BinOnlyStruct"),
        "expected BinOnlyStruct in bin listing: {bin_names:?}"
    );
    assert!(
        !bin_names.iter().any(|n| n.contains("LibOnlyStruct")),
        "bin node_id must NOT leak sibling lib items: {bin_names:?}"
    );
}
