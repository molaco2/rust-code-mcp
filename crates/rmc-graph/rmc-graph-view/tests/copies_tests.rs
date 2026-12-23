use super::*;

/// A call row: `caller` of kind `kind` calls `callee` at `start..end` of `file`.
fn site(caller: &str, kind: &str, start: u32, file: &str) -> EnrichedCallSite {
    EnrichedCallSite {
        caller_qualified_name: Some(caller.to_owned()),
        caller_target_kind: Some(kind.to_owned()),
        callee_qualified_name: "config::paths::data_dir".to_owned(),
        callee_target_kind: Some("lib".to_owned()),
        file: file.to_owned(),
        start,
        end: start + 8,
        category: "Read".to_owned(),
        reference_kind: "direct_call".to_owned(),
    }
}

/// An empty role map has no classes: the copies of a site are the rows with its file and span.
fn collapse(rows: Vec<EnrichedCallSite>) -> Vec<(String, String, Vec<String>)> {
    let mut out: Vec<_> = collapse_call_sites(rows, &RoleMap::default(), CallSide::Caller)
        .into_iter()
        .map(|row| {
            (
                row.site.caller_qualified_name.unwrap_or_default(),
                row.site.caller_target_kind.unwrap_or_default(),
                row.kinds,
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn a_site_keeps_its_production_copy_whatever_the_read_order() {
    let db = "crates/store/src/db.rs";
    for rows in [
        vec![
            site("store::db::open_default", "test", 10, db),
            site("store::db::open_default", "lib", 10, db),
        ],
        vec![
            site("store::db::open_default", "lib", 10, db),
            site("store::db::open_default", "test", 10, db),
        ],
    ] {
        assert_eq!(
            collapse(rows),
            [(
                "store::db::open_default".to_owned(),
                "lib".to_owned(),
                vec!["lib".to_owned(), "test".to_owned()]
            )],
            "one row, the lib copy, with the kinds of both copies"
        );
    }
}

#[test]
fn test_code_keeps_its_one_test_kind_and_the_kinds_of_every_copy_are_a_union() {
    let rows = vec![
        site("store::db::tests::t", "test", 40, "crates/store/src/db.rs"),
        site("app::common::f", "lib", 5, "crates/app/src/common.rs"),
        site("app::common::f", "bin", 5, "crates/app/src/common.rs"),
        site("app::common::f", "test", 5, "crates/app/src/common.rs"),
    ];
    assert_eq!(
        collapse(rows),
        [
            (
                "app::common::f".to_owned(),
                "lib".to_owned(),
                vec!["bin".to_owned(), "lib".to_owned(), "test".to_owned()]
            ),
            (
                "store::db::tests::t".to_owned(),
                "test".to_owned(),
                Vec::new()
            ),
        ]
    );
}

/// On-point slice 3b: the home kinds drop the cargo-test copy of production code, and keep `test`
/// for code that exists only in test builds.
#[test]
fn home_kinds_are_the_production_kinds_or_test_for_test_only_code() {
    let kinds = |list: &[&str]| list.iter().map(|kind| (*kind).to_owned()).collect::<Vec<_>>();
    assert_eq!(home_kinds(&kinds(&["lib", "test"])), kinds(&["lib"]));
    assert_eq!(home_kinds(&kinds(&["bin", "test"])), kinds(&["bin"]));
    assert_eq!(home_kinds(&kinds(&["bin", "lib", "test"])), kinds(&["bin", "lib"]));
    assert_eq!(home_kinds(&kinds(&["test"])), kinds(&["test"]));
    assert_eq!(home_kinds(&kinds(&["Example", "Test"])), kinds(&["example"]));
}

/// On-point slice 3b: the `caller_target_kinds` filter of a call slice matches the home kinds.
/// `["test"]` keeps test-only callers, `["lib"]` library callers, and each kept row keeps its
/// full union of kinds.
#[test]
fn the_caller_kinds_filter_matches_the_home_kinds_and_keeps_the_union() {
    let db = "crates/store/src/db.rs";
    let rows = vec![
        site("store::db::open_default", "lib", 10, db),
        site("store::db::open_default", "test", 10, db),
        site("store::db::tests::t", "test", 40, db),
        site("cli::main", "bin", 5, "crates/cli/src/main.rs"),
        site("cli::main", "test", 5, "crates/cli/src/main.rs"),
    ];
    let slice = || {
        let collapsed = collapse_call_sites(rows.clone(), &RoleMap::default(), CallSide::Caller);
        let kinds = collapsed
            .iter()
            .filter(|row| !row.kinds.is_empty())
            .map(|row| (call_row_key(&row.site), row.kinds.clone()))
            .collect();
        let callers = collapsed.into_iter().map(|row| row.site).collect();
        crate::CallSlice::new(callers, Vec::new(), None, None, 1).with_caller_kinds(kinds)
    };
    let filtered = |allowed: &[&str]| {
        let allowed: BTreeSet<String> = allowed.iter().map(|kind| (*kind).to_owned()).collect();
        let mut slice = slice();
        slice.apply_target_kind_filters(Some(&allowed), None);
        let mut names: Vec<(String, Vec<String>)> = slice
            .callers()
            .iter()
            .map(|row| {
                (
                    row.caller_qualified_name.clone().unwrap_or_default(),
                    slice.caller_target_kinds(row).to_vec(),
                )
            })
            .collect();
        names.sort();
        names
    };
    let both = |first: &str| vec![first.to_owned(), "test".to_owned()];
    assert_eq!(filtered(&["test"]), [("store::db::tests::t".to_owned(), Vec::new())]);
    assert_eq!(filtered(&["lib"]), [("store::db::open_default".to_owned(), both("lib"))]);
    assert_eq!(filtered(&["bin"]), [("cli::main".to_owned(), both("bin"))]);
    assert_eq!(filtered(&["lib", "test"]).len(), 2);
}

#[test]
fn two_sites_and_two_callers_stay_apart() {
    let rows = vec![
        site("a::f", "lib", 10, "crates/a/src/lib.rs"),
        site("a::f", "lib", 30, "crates/a/src/lib.rs"),
        site("a::g", "lib", 10, "crates/a/src/other.rs"),
    ];
    assert_eq!(collapse(rows).len(), 3);
}
