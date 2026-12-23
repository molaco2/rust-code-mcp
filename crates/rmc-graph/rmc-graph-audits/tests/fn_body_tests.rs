use super::*;

#[test]
fn pattern_filter_defaults_and_rejects_unknown_names() {
    assert_eq!(
        parse_pattern_filter(None).unwrap().len(),
        ALL_PATTERNS.len()
    );
    assert_eq!(
        parse_pattern_filter(Some(&["unwrap".to_string()]))
            .unwrap()
            .len(),
        1
    );
    assert!(parse_pattern_filter(Some(&["bogus".to_string()])).is_err());
}

#[test]
fn fn_body_prefilter_never_skips_when_self_recursion_is_enabled() {
    let self_only = HashSet::from(["self_recursion"]);
    let all: HashSet<&str> = ALL_PATTERNS.iter().copied().collect();
    for text in ["", "pub fn rec() { rec(); }", "pub fn plain() -> u8 { 1 }"] {
        assert!(source_may_match_patterns(text, &self_only, false));
        assert!(source_may_match_patterns(text, &all, false));
    }
}

#[test]
fn fn_body_prefilter_covers_each_non_recursive_pattern_individually() {
    let clean = "pub fn add(a: u32, b: u32) -> u32 { a + b }";
    let cases: &[(&str, &[&str])] = &[
        ("unwrap", &["fn f(x: Option<u8>) { x.unwrap(); }"]),
        ("expect", &["fn f(x: Option<u8>) { x.expect(\"ok\"); }"]),
        (
            "unwrap_unchecked",
            &[
                "fn f(x: Option<u8>) { unsafe { x.unwrap_unchecked() }; }",
                "fn g(x: Result<u8, u8>) { unsafe { x.unwrap_err_unchecked() }; }",
            ],
        ),
        (
            "panic_macros",
            &[
                "fn a() { panic!(); }",
                "fn b() { unreachable!(); }",
                "fn c() { todo!(); }",
                "fn d() { unimplemented!(); }",
            ],
        ),
        (
            "transmute",
            &["fn f() { std::mem::transmute::<u8, u8>(0); }"],
        ),
        ("unbounded_loop", &["fn f() { loop {} }"]),
    ];
    for &(pattern, positives) in cases {
        let set = HashSet::from([pattern]);
        assert!(!source_may_match_patterns(clean, &set, false), "{pattern}");
        for &src in positives {
            assert!(
                source_may_match_patterns(src, &set, false),
                "{pattern}: {src}"
            );
        }
    }
    let transmute = HashSet::from(["transmute"]);
    assert!(source_may_match_patterns(
        "fn f() { alias_cast(0); }",
        &transmute,
        true
    ));

    let await_guard = HashSet::from(["await_in_guard_scope"]);
    assert!(!source_may_match_patterns(
        "async fn f() { work().await; }",
        &await_guard,
        false
    ));
    assert!(!source_may_match_patterns(
        "fn f() { let _g = m.lock(); }",
        &await_guard,
        false
    ));
    for needle in GUARD_TEXT_NEEDLES {
        let src = format!("async fn f() {{ let _g = {needle}; work().await; }}");
        assert!(
            source_may_match_patterns(&src, &await_guard, false),
            "guard needle `{needle}` + await must pass pre-filter"
        );
    }
}
