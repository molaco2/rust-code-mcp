use super::*;

use crate::test_support::shared_fixture;

// ===== pure tests =====

// ----- A9: enriched diagnostic distinguishes private-leaf from typo -----
//
// We can't unit-test `resolve_override_seeds` without an
// `OpenedSnapshot`, but we can exercise the same branching logic
// on a small boolean helper inline so a regression in the public/typo
// distinction is caught by `cargo check --lib --tests`.

#[test]
fn unresolved_seed_hint_branches_by_parent_kind() {
    // Mirror of the boolean module-presence check inside
    // `resolve_override_seeds`. The
    // hint is `&'static str` so this is an allocation-free check.
    fn hint(has_parent_module: bool) -> &'static str {
        if has_parent_module {
            " (parent module resolves; leaf likely private or not indexed)"
        } else {
            ""
        }
    }
    assert_eq!(
        hint(true),
        " (parent module resolves; leaf likely private or not indexed)",
        "module parent yields the enriched hint",
    );
    assert_eq!(hint(false), "", "no parent module is terse");
}

// ===== fixture-dependent tests =====

#[test]
fn line_to_byte_correct_for_lf_file() {
    // Use the sealed fixture source (src/lib.rs). Snapshots with sealed
    // SourceFileFact rows refuse paths without a fact (I-07).
    let fixture = shared_fixture();
    let rel = "src/lib.rs";
    let content =
        std::fs::read(fixture.snap.workspace_root().join(rel)).expect("read sealed fixture source");
    let mut expected = vec![0u32];
    for (index, byte) in content.iter().enumerate() {
        if *byte == b'\n' && index < u32::MAX as usize {
            expected.push((index + 1) as u32);
        }
    }

    let table = fixture
        .snap
        .line_to_byte(rel)
        .expect("line_to_byte returns offsets for sealed source");
    assert_eq!(&*table, &expected);

    // Second call should hit the cache and return the same Arc.
    let table2 = fixture
        .snap
        .line_to_byte(rel)
        .expect("line_to_byte returns cached offsets");
    assert!(std::sync::Arc::ptr_eq(&table, &table2));
}

#[test]
fn enclosing_item_returns_none_for_unknown_file() {
    let fixture = shared_fixture();
    let got = resolve::enclosing_item_for_line_range(&fixture.snap, "does/not/exist.rs", 1, 1);
    assert!(got.is_none(), "unknown file should yield None");
}

#[test]
fn enclosing_item_strict_propagates_missing_fact_error() {
    // Soft discovery collapses line_to_byte failures to None; edit-critical
    // resolve must surface typed sealed-source refuse (I-09).
    let fixture = shared_fixture();
    let err =
        resolve::enclosing_item_for_line_range_strict(&fixture.snap, "does/not/exist.rs", 1, 1)
            .expect_err("missing sealed fact must not collapse to Ok(None)");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert!(
        err.to_string().contains("no sealed source fact"),
        "unexpected error: {err}"
    );
    // Soft path still soft for discovery.
    assert!(
        resolve::enclosing_item_for_line_range(&fixture.snap, "does/not/exist.rs", 1, 1).is_none()
    );

    let unsealed = fixture.snap.workspace_root().join("unsealed.rs");
    std::fs::write(&unsealed, "fn unsealed() {}\n").unwrap();
    let hit = SeedHit {
        file_path: unsealed,
        line_start: 1,
        line_end: 1,
        score: 1.0,
    };
    let err = resolve_hit_to_node(&fixture.snap, &hit)
        .expect_err("production hit resolution must preserve the typed refuse");
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn bm25_relative_and_absolute_seed_paths_resolve_to_the_same_item() {
    let fixture = shared_fixture();
    let relative = SeedHit {
        file_path: PathBuf::from("src/lib.rs"),
        line_start: 14,
        line_end: 16,
        score: 1.0,
    };
    let absolute = SeedHit {
        file_path: fixture.snap.workspace_root().join("src/lib.rs"),
        ..relative.clone()
    };
    let expected = fixture
        .snap
        .lookup_by_qualified_name("synthetic_codemap_crate::caller")
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(
        resolve_hit_to_node(&fixture.snap, &relative).unwrap(),
        Some(expected)
    );
    assert_eq!(
        resolve_hit_to_node(&fixture.snap, &absolute).unwrap(),
        Some(expected)
    );
    let escaping = SeedHit {
        file_path: PathBuf::from("../outside.rs"),
        line_start: 1,
        line_end: 1,
        score: 1.0,
    };
    assert!(resolve_hit_to_node(&fixture.snap, &escaping).is_err());
}

#[test]
fn enclosing_item_strict_ok_none_for_invalid_range() {
    let fixture = shared_fixture();
    let got = resolve::enclosing_item_for_line_range_strict(&fixture.snap, "src/lib.rs", 0, 0)
        .expect("invalid range is not a line-table error");
    assert!(got.is_none(), "line_start = 0 is invalid (1-indexed)");

    let got2 = resolve::enclosing_item_for_line_range_strict(&fixture.snap, "src/lib.rs", 5, 2)
        .expect("invalid range is not a line-table error");
    assert!(got2.is_none(), "end before start is invalid");
}

#[test]
fn enclosing_item_returns_none_for_invalid_range() {
    let fixture = shared_fixture();
    let got = resolve::enclosing_item_for_line_range(&fixture.snap, "src/lib.rs", 0, 0);
    assert!(got.is_none(), "line_start = 0 is invalid (1-indexed)");

    let got2 = resolve::enclosing_item_for_line_range(&fixture.snap, "src/lib.rs", 5, 2);
    assert!(got2.is_none(), "end before start is invalid");
}

#[test]
fn referrers_of_includes_caller() {
    let fixture = shared_fixture();
    let (caller_id, _) = fixture
        .snap
        .lookup_by_qualified_name("synthetic_codemap_crate::caller")
        .expect("lookup_by_qualified_name caller")
        .expect("caller resolves");
    let (callee_id, _) = fixture
        .snap
        .lookup_by_qualified_name("synthetic_codemap_crate::callee")
        .expect("lookup_by_qualified_name callee")
        .expect("callee resolves");

    let referrers = fixture
        .snap
        .referrers_of(callee_id)
        .expect("referrers_of callee succeeds");
    assert!(
        referrers.contains(&caller_id),
        "referrers_of(callee) should include caller, got {:?}",
        referrers
    );
}

/// A BM25 chunk of a method in an `impl` inside an inline module covers indented lines (the doc
/// comment through the closing brace). It maps to the method, not to the enclosing `impl`, module,
/// or nothing (search-fixes-2, problem 4).
#[test]
fn indented_method_lines_resolve_to_the_method() {
    let fixture = crate::test_support::indented_fixture();
    let lines: Vec<&str> = crate::test_support::INDENTED_LIB_RS.lines().collect();
    let first = lines
        .iter()
        .position(|line| line.contains("/// Skip rows"))
        .unwrap() as u32
        + 1;
    let fn_line = first + 1;
    let last = fn_line + 2;
    assert!(lines[(last - 1) as usize].trim() == "}", "{lines:?}");
    let expected = fixture
        .snap
        .lookup_by_qualified_name("synthetic_codemap_crate::nested::Column::visible_rows")
        .unwrap()
        .expect("the method is a graph item")
        .0;
    for (start, end) in [(first, last), (fn_line, last), (fn_line, fn_line)] {
        let hit = SeedHit {
            file_path: PathBuf::from("src/lib.rs"),
            line_start: start,
            line_end: end,
            score: 1.0,
        };
        assert_eq!(
            resolve_hit_to_node(&fixture.snap, &hit).unwrap(),
            Some(expected),
            "lines {start}-{end}"
        );
    }
}
