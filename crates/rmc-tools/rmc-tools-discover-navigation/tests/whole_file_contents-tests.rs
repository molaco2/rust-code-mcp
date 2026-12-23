use super::*;
use crate::discover::DiscoverDiagnostic;
use crate::discover::navigation::list_contents_in_snapshot;
use crate::response::ListPage;
use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
use rmc_tools_test_support::role_fixture::RoleFixture;
use serde_json::json;

fn run_list(
    snap: &OpenedSnapshot,
    dir: &str,
    body: serde_json::Value,
) -> Result<crate::discover::DiscoverResponse, McpError> {
    let params = serde_json::from_value(body).expect("list_contents params");
    let page = ListPage {
        offset: 0,
        limit: 50,
        summary: false,
    };
    list_contents_in_snapshot(dir, snap, params, page, false)
}

fn names(resp: &crate::discover::DiscoverResponse) -> Vec<String> {
    resp.candidates
        .iter()
        .filter_map(|c| c.qualified_name.clone())
        .collect()
}

#[test]
fn resolves_root_path_attr_integration_test_and_rejects_invalid_targets() {
    let fixture = RoleFixture::new("whole-file-contents");
    let dir = fixture.root().display().to_string();
    let list = |body| run_list(&fixture.snapshot, &dir, body);

    let abs = fixture.root().join("app/src/lib.rs").display().to_string();
    let lib = list(json!({"target":{"file":abs},"item_kinds":["function"]})).expect("lib");
    assert!(names(&lib).iter().any(|n| n == "app::prod"));
    let meta = lib.summary.unwrap().mode_metadata.unwrap();
    assert_eq!(meta["resolution"], "file_module");
    let lib_rt = list(json!({"target":meta["resolved_target"],"item_kinds":["function"]})).unwrap();
    assert!(names(&lib_rt).iter().any(|n| n == "app::prod"));

    let path_mod =
        list(json!({"target":{"file":"./app/tests/unit/x.rs"},"include_tests":true})).unwrap();
    assert_eq!(names(&path_mod), ["app::x::path_helper"]);

    let it_prod = list(json!({"target":{"file":"app/tests/it.rs"}})).unwrap();
    assert!(it_prod.candidates.is_empty());
    let it_all = list(
        json!({"target":{"file":"app/tests/it.rs"},"item_kinds":["function"],"include_tests":true}),
    )
    .unwrap();
    assert_eq!(names(&it_all), ["it::integration_helper", "it::it"]);

    let bad_cases = [
        (json!({"file":"app/src/orphan.rs"}), "unresolved_name"),
        (json!({"file":"../outside.rs"}), "invalid_value"),
        (
            json!({"file":"app/src/lib.rs","qualified_name":"app"}),
            "conflicting_fields",
        ),
        (
            json!({"file":"app/src/lib.rs","line_end":3}),
            "missing_field",
        ),
    ];
    for (target, expected_kind) in bad_cases {
        let err = list(json!({"target":target})).unwrap_err();
        assert_eq!(err.data.unwrap()["kind"], expected_kind);
    }
}

#[test]
fn scopes_declarations_for_file_modules_and_filters_non_module_items() {
    let fixture = DeclarationsFixture::new("whole-file-decls");
    let dir = fixture.root().display().to_string();
    let dropped = run_list(
        &fixture.snapshot,
        &dir,
        json!({"target":{"file":"app/src/dropped.rs"}}),
    )
    .unwrap();
    assert_eq!(names(&dropped), ["app::dropped::kept"]);
    let rt_target = dropped.summary.unwrap().mode_metadata.unwrap()["resolved_target"].clone();
    let round_trip = run_list(&fixture.snapshot, &dir, json!({"target": rt_target})).unwrap();
    assert_eq!(names(&round_trip), ["app::dropped::kept"]);
    assert!(
        dropped
            .diagnostics
            .iter()
            .any(|d| matches!(d, DiscoverDiagnostic::DeclarationsIncomplete { .. }))
    );

    let rtxn = fixture.snapshot.read_txn().unwrap();
    let span_index = fixture.snapshot.span_index();
    let ids: Vec<NodeId> = span_index["app/src/clean.rs"]
        .iter()
        .map(|&(_, _, id)| id)
        .collect();
    let fn_only = HashSet::from([ItemKind::Function]);
    let items = collect_non_module_file_items(&rtxn, &ids, false, Some(&fn_only)).unwrap();
    assert!(
        items
            .iter()
            .any(|n| n.qualified_name == "app::clean::present")
    );
}
