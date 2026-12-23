// rmc-boundary: test-tooling
//! Unit tests of the golden value checks of `mcp_tool_matrix`.

use serde_json::{Value, json};

use super::golden::{
    GoldenSet, GoldenState, Outcome, ValueCheck, grade, merge_golden_text, rpc_error_document,
    values_equal,
};

fn golden(cases: Value) -> anyhow::Result<GoldenSet> {
    let mut set = GoldenSet::new();
    merge_golden_text(
        &mut set,
        json!({ "version": 1, "cases": cases })
            .to_string()
            .as_bytes(),
    )?;
    Ok(set)
}

fn one_check(check: Value) -> ValueCheck {
    let set = golden(json!({ "c": { "checks": [check] } })).expect("valid golden");
    set["c"].checks[0].clone()
}

fn payload() -> Value {
    json!({
        "status": "ok",
        "data": {
            "candidates": [
                { "qualified_name": "a::f", "file": "a.rs", "line_start": 3, "loc": { "line": 3 } },
                { "qualified_name": "a::g", "file": "a.rs", "line_start": 9, "score": 0.5 }
            ],
            "list_meta": { "total_match_count": 2, "score": 1.0 },
            "note": "two rows"
        }
    })
}

#[test]
fn equals_compares_numbers_by_value() {
    let doc = payload();
    assert!(
        one_check(json!({"at": "/data/list_meta/total_match_count", "equals": 2}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/list_meta/total_match_count", "equals": 2.0}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/list_meta/score", "equals": 1}))
            .evaluate(&doc)
            .is_ok()
    );
    let miss = one_check(json!({"at": "/data/list_meta/total_match_count", "equals": 3}))
        .evaluate(&doc)
        .unwrap_err();
    assert!(miss.contains("expected 3, got 2"), "{miss}");
    let gone = one_check(json!({"at": "/data/nope", "equals": null}))
        .evaluate(&doc)
        .unwrap_err();
    assert!(gone.contains("got nothing"), "{gone}");
    assert!(values_equal(
        &json!({"a": [1, 2.0]}),
        &json!({"a": [1.0, 2]})
    ));
    assert!(!values_equal(&json!({"a": 1}), &json!({"a": 1, "b": 2})));
}

#[test]
fn length_checks_count_arrays_and_objects() {
    let doc = payload();
    assert!(
        one_check(json!({"at": "/data/candidates", "len": 2}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/candidates", "min_len": 1}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/candidates", "max_len": 2}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/list_meta", "len": 2}))
            .evaluate(&doc)
            .is_ok()
    );
    let short = one_check(json!({"at": "/data/candidates", "min_len": 3}))
        .evaluate(&doc)
        .unwrap_err();
    assert!(short.contains("min_len: expected 3, got 2"), "{short}");
    let long = one_check(json!({"at": "/data/candidates", "max_len": 1}))
        .evaluate(&doc)
        .unwrap_err();
    assert!(long.contains("max_len: expected 1, got 2"), "{long}");
    let scalar = one_check(json!({"at": "/data/note", "len": 1}))
        .evaluate(&doc)
        .unwrap_err();
    assert!(scalar.contains("not an array or object"), "{scalar}");
}

#[test]
fn numeric_bounds_need_a_number() {
    let doc = payload();
    assert!(
        one_check(json!({"at": "/data/list_meta/total_match_count", "min": 2}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/list_meta/total_match_count", "max": 2}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/list_meta/total_match_count", "min": 2.5}))
            .evaluate(&doc)
            .is_err()
    );
    assert!(
        one_check(json!({"at": "/data/note", "min": 0}))
            .evaluate(&doc)
            .is_err()
    );
}

#[test]
fn row_checks_match_plain_keys_and_pointers() {
    let doc = payload();
    let has = |fields: Value| {
        one_check(json!({"at": "/data/candidates", "has_row": fields})).evaluate(&doc)
    };
    let lacks = |fields: Value| {
        one_check(json!({"at": "/data/candidates", "lacks_row": fields})).evaluate(&doc)
    };
    assert!(has(json!({"qualified_name": "a::f", "line_start": 3})).is_ok());
    assert!(has(json!({"qualified_name": "a::f", "/loc/line": 3})).is_ok());
    assert!(has(json!({"score": 0.5})).is_ok());
    // Every field must match in the same row.
    assert!(has(json!({"qualified_name": "a::f", "line_start": 9})).is_err());
    // A field missing from the row does not match, even against null.
    assert!(has(json!({"score": null})).is_err());
    assert!(lacks(json!({"qualified_name": "a::h"})).is_ok());
    let found = lacks(json!({"qualified_name": "a::g"})).unwrap_err();
    assert!(found.contains("has a row with"), "{found}");
    let not_array = one_check(json!({"at": "/data/list_meta", "has_row": {"x": 1}}))
        .evaluate(&doc)
        .unwrap_err();
    assert!(not_array.contains("not an array"), "{not_array}");
}

#[test]
fn presence_and_text_checks() {
    let doc = payload();
    assert!(
        one_check(json!({"at": "/data/list_meta", "present": true}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/coverage", "present": false}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/coverage", "present": true}))
            .evaluate(&doc)
            .is_err()
    );
    assert!(
        one_check(json!({"at": "/data/list_meta", "present": false}))
            .evaluate(&doc)
            .is_err()
    );
    assert!(
        one_check(json!({"at": "/data/note", "contains_text": "two"}))
            .evaluate(&doc)
            .is_ok()
    );
    // A non-string value is searched as compact JSON; "" is the whole document.
    assert!(
        one_check(json!({"at": "", "contains_text": "\"line_start\":9"}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/note", "contains_text": "three"}))
            .evaluate(&doc)
            .is_err()
    );
}

#[test]
fn rpc_rejections_are_graded_as_a_document() {
    let doc = rpc_error_document(
        -32602,
        "unknown item kind `widget`",
        Some(&json!({"kind": "x"})),
    );
    assert!(
        one_check(json!({"at": "/code", "equals": -32602}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/message", "contains_text": "widget"}))
            .evaluate(&doc)
            .is_ok()
    );
    assert!(
        one_check(json!({"at": "/data/kind", "equals": "x"}))
            .evaluate(&doc)
            .is_ok()
    );
    let bare = rpc_error_document(-32602, "m", None);
    assert!(
        one_check(json!({"at": "/data", "present": false}))
            .evaluate(&bare)
            .is_ok()
    );
}

#[test]
fn malformed_checks_and_entries_are_refused() {
    let refuse = |cases: Value, needle: &str| {
        let error = format!("{:#}", golden(cases).expect_err("must be refused"));
        assert!(error.contains(needle), "expected `{needle}` in: {error}");
    };
    refuse(
        json!({"c": {"checks": [{"at": "/a", "len": 1, "min_len": 1}]}}),
        "exactly one assertion",
    );
    refuse(
        json!({"c": {"checks": [{"at": "/a", "size": 1}]}}),
        "unknown check key `size`",
    );
    refuse(json!({"c": {"checks": [{"len": 1}]}}), "needs `at`");
    refuse(
        json!({"c": {"checks": [{"at": "a", "len": 1}]}}),
        "start with `/`",
    );
    refuse(
        json!({"c": {"checks": [{"at": "/a"}]}}),
        "needs one assertion",
    );
    refuse(
        json!({"c": {"checks": [{"at": "/a", "has_row": {}}]}}),
        "at least one field",
    );
    refuse(json!({"c": {"checks": []}}), "at least one check");
    refuse(
        json!({"c": {"checks": [{"at": "/a", "len": 1, "defect": "01 I-1"}]}}),
        "not listed in `known_defect`",
    );
    refuse(
        json!({"c": {"known_defect": ["01 I-1", "01 I-2"], "checks": [{"at": "/a", "len": 1, "defect": "01 I-1"}]}}),
        "`01 I-2` tags no check",
    );
    refuse(
        json!({"c": {"golden": "unknown", "reason": " "}}),
        "needs a reason",
    );
    refuse(
        json!({"c": {"golden": "unknown", "reason": "r", "checks": [{"at": "/a", "len": 1}]}}),
        "has no checks",
    );
    refuse(
        json!({"c": {"golden": "maybe", "checks": [{"at": "/a", "len": 1}]}}),
        "`checked` or `unknown`",
    );
    refuse(
        json!({"c": {"checks": [{"at": "/a", "len": 1}], "extra": 1}}),
        "unknown field",
    );
    refuse(
        json!({"c": {"expect": [-32602], "checks": [{"at": "/a", "len": 1}]}}),
        "must be an object",
    );
    refuse(
        json!({"c": {"golden": "unknown", "reason": "r", "expect": {"rpc_error_codes": [-32602]}}}),
        "has no checks",
    );

    let mut set = golden(json!({"c": {"checks": [{"at": "/a", "len": 1}]}})).unwrap();
    let twice = merge_golden_text(
        &mut set,
        json!({"version": 1, "cases": {"c": {"checks": [{"at": "/a", "len": 1}]}}})
            .to_string()
            .as_bytes(),
    )
    .expect_err("a case defined twice is refused");
    assert!(format!("{twice:#}").contains("defined twice"));
    let mut other = GoldenSet::new();
    let version = merge_golden_text(&mut other, br#"{"version": 2, "cases": {}}"#).unwrap_err();
    assert!(format!("{version:#}").contains("unsupported"));
}

#[test]
fn outcomes_follow_plain_and_tagged_failures() {
    let doc = payload();
    let set = golden(json!({
        "plain": {"checks": [
            {"at": "/data/candidates", "len": 2},
            {"at": "/data/list_meta/total_match_count", "equals": 2}]},
        "regressed": {"checks": [{"at": "/data/candidates", "len": 5}]},
        "known": {"known_defect": ["12 I-1"], "checks": [
            {"at": "/data/candidates", "len": 2},
            {"at": "/data/candidates", "has_row": {"qualified_name": "a::z"}, "defect": "12 I-1"}]},
        "fixed": {"known_defect": ["12 I-1"], "checks": [
            {"at": "/data/candidates", "has_row": {"qualified_name": "a::f"}, "defect": "12 I-1"}]},
        "half_fixed": {"known_defect": ["12 I-1", "13 I-1"], "checks": [
            {"at": "/data/candidates", "has_row": {"qualified_name": "a::f"}, "defect": "12 I-1"},
            {"at": "/data/candidates", "len": 9, "defect": "13 I-1"}]},
        "known_and_regressed": {"known_defect": ["12 I-1"], "checks": [
            {"at": "/data/candidates", "len": 7},
            {"at": "/data/candidates", "len": 9, "defect": "12 I-1"}]},
        "unknown": {"golden": "unknown", "reason": "no source for the right value"}
    }))
    .unwrap();

    let pass = grade(set.get("plain"), true, Vec::new(), &doc);
    assert_eq!(pass.outcome, Outcome::Pass);
    assert_eq!((pass.golden, pass.checks_run), (GoldenState::Checked, 2));

    let fail = grade(set.get("regressed"), true, Vec::new(), &doc);
    assert_eq!(fail.outcome, Outcome::Fail);
    assert!(
        fail.failures[0].starts_with("golden `/data/candidates` len"),
        "{:?}",
        fail.failures
    );

    let known = grade(set.get("known"), true, Vec::new(), &doc);
    assert_eq!(known.outcome, Outcome::KnownFail);
    assert!(known.failures.is_empty());
    assert!(
        known.known_failures[0].starts_with("[12 I-1] golden"),
        "{:?}",
        known.known_failures
    );

    let fixed = grade(set.get("fixed"), true, Vec::new(), &doc);
    assert_eq!(fixed.outcome, Outcome::UnexpectedPass);
    assert_eq!(fixed.defects_now_passing, vec!["12 I-1"]);

    let half = grade(set.get("half_fixed"), true, Vec::new(), &doc);
    assert_eq!(half.outcome, Outcome::UnexpectedPass);
    assert_eq!(half.defects_now_passing, vec!["12 I-1"]);
    assert_eq!(half.known_failures.len(), 1);

    let masked = grade(set.get("known_and_regressed"), true, Vec::new(), &doc);
    assert_eq!(
        masked.outcome,
        Outcome::Fail,
        "an untagged failure is never masked"
    );

    // An `expect` failure is plain, whatever the golden says.
    let expect = grade(
        set.get("known"),
        true,
        vec!["expected status in [\"ok\"]".into()],
        &doc,
    );
    assert_eq!(expect.outcome, Outcome::Fail);

    let unknown = grade(set.get("unknown"), true, Vec::new(), &doc);
    assert_eq!(
        (unknown.outcome, unknown.golden, unknown.checks_run),
        (Outcome::Pass, GoldenState::Unknown, 0)
    );

    let none = grade(None, true, Vec::new(), &doc);
    assert_eq!(
        (none.outcome, none.golden),
        (Outcome::Pass, GoldenState::None)
    );
}

#[test]
fn expect_defect_explains_the_cases_own_expectation() {
    let doc = rpc_error_document(-32602, "no node found", None);
    let set = golden(json!({
        "anchor": {"known_defect": ["04 I-1"], "expect_defect": "04 I-1", "checks": [
            {"at": "/data/candidates", "min_len": 1, "defect": "04 I-1"}]}
    }))
    .unwrap();
    let today = grade(
        set.get("anchor"),
        true,
        vec!["unexpected RPC error -32602".into()],
        &doc,
    );
    assert_eq!(today.outcome, Outcome::KnownFail);
    assert_eq!(today.known_failures.len(), 2);

    let fixed_doc = json!({"data": {"candidates": [{"qualified_name": "x"}]}});
    let fixed = grade(set.get("anchor"), true, Vec::new(), &fixed_doc);
    assert_eq!(fixed.outcome, Outcome::UnexpectedPass);
}

#[test]
fn a_transport_failure_always_fails_and_skips_the_checks() {
    let set = golden(json!({
        "known": {"known_defect": ["12 I-1"], "checks": [{"at": "/x", "len": 1, "defect": "12 I-1"}]}
    }))
    .unwrap();
    let grade = grade(
        set.get("known"),
        false,
        vec!["tool call timed out after 5s".into()],
        &Value::Null,
    );
    assert_eq!(grade.outcome, Outcome::Fail);
    assert_eq!(grade.checks_run, 0);
    assert_eq!(grade.failures, vec!["tool call timed out after 5s"]);
}
