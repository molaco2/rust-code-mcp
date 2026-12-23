use super::{
    NavTarget, ReadRange, TargetError, normalize_crate_name, parse_bytes_flag, parse_lines_flag,
    parse_nav_target, parse_percent, parse_read_range, parse_rule, parse_trail_step,
};

#[test]
fn read_ranges_parse_lines_and_bytes_and_reject_invalid_bounds() {
    let (p, r) = parse_read_range("src/run.rs:10-25").expect("valid range");
    assert_eq!(p, "src/run.rs");
    assert_eq!(r, Some(ReadRange::Lines { start: 10, end: 25 }));
    assert_eq!(
        parse_bytes_flag("0:512").expect("valid bytes"),
        ReadRange::Bytes {
            offset: 0,
            length: 512,
        }
    );
    assert!(parse_lines_flag("0-10").is_err());
    assert!(parse_lines_flag("20-10").is_err());
    assert!(parse_bytes_flag("0:0").is_err());
}

#[test]
fn nav_targets_distinguish_ref_id_span_file_and_symbol() {
    assert_eq!(parse_nav_target("@1").unwrap(), NavTarget::Ref("@1".into()));
    assert_eq!(
        parse_nav_target("id:deadbeef").unwrap(),
        NavTarget::NodeId("deadbeef".into())
    );
    assert_eq!(
        parse_nav_target("src/lib.rs:5-9").unwrap(),
        NavTarget::FileSpan {
            file: "src/lib.rs".into(),
            line_start: 5,
            line_end: 9,
        }
    );
    assert_eq!(
        parse_nav_target("rmc_cli::run").unwrap(),
        NavTarget::QualifiedName("rmc_cli::run".into())
    );
    assert_eq!(
        parse_nav_target("src/lib.rs").unwrap(),
        NavTarget::File("src/lib.rs".into())
    );
}

#[test]
fn trail_steps_and_rules_and_percents_parse_cleanly() {
    let step = parse_trail_step("call-tree:2").expect("call-tree");
    assert_eq!(step["depth"], 2);
    assert_eq!(step["include_call_trees"], true);
    assert!(matches!(
        parse_trail_step("show-callers:3"),
        Err(TargetError::UseCallTree(3))
    ));
    let refs = parse_trail_step("references:by-module").expect("grouped refs");
    assert_eq!(refs["group_by_module"], true);
    let rule = parse_rule("rmc-tools-* -> rmc-server").expect("rule");
    assert_eq!(rule["consumer"], "rmc_tools_*");
    assert_eq!(rule["producer"], "rmc_server");
    assert!((parse_percent("85%").unwrap() - 0.85).abs() < 1e-9);
    assert!(parse_percent("150%").is_err());
    assert_eq!(normalize_crate_name("rmc-cli"), "rmc_cli");
}

#[test]
fn single_line_spans_and_edge_cases_reject_malformed_inputs() {
    let (p, r) = parse_read_range("Cargo.toml:42").expect("single line");
    assert_eq!(p, "Cargo.toml");
    assert_eq!(r, Some(ReadRange::Lines { start: 42, end: 42 }));
    let (plain, none) = parse_read_range("Cargo.toml").expect("plain path");
    assert_eq!(plain, "Cargo.toml");
    assert_eq!(none, None);
    assert_eq!(parse_read_range(""), Err(TargetError::EmptyTarget));
    assert!(parse_bytes_flag("not-a-range").is_err());
    assert!(parse_nav_target("").is_err());
    assert!(parse_nav_target("id:123").is_err());
    assert!(parse_nav_target("id:zzzzzzzz").is_err());
    assert_eq!(
        parse_nav_target("Config").unwrap(),
        NavTarget::QualifiedName("Config".into())
    );
}

#[test]
fn all_trail_step_variants_and_bounds_validate() {
    assert_eq!(parse_trail_step("zoom-in").unwrap()["step"], "zoom_in");
    assert_eq!(parse_trail_step("zoom_out").unwrap()["step"], "zoom_out");
    assert_eq!(parse_trail_step("show-body").unwrap()["step"], "show_body");
    assert_eq!(parse_trail_step("show-callers").unwrap()["depth"], 1);
    assert_eq!(parse_trail_step("show-callers:1").unwrap()["depth"], 1);
    assert!(parse_trail_step("show-callers:0").is_err());
    assert!(parse_trail_step("call-tree:0").is_err());
    assert!(parse_trail_step("call-tree:9").is_err());
    let imp = parse_trail_step("follow-trail:importers").expect("importers");
    assert_eq!(imp["kind"], "importers");
    assert!(parse_trail_step("unknown-step").is_err());
    assert!(parse_rule("no-arrow").is_err());
    assert!(parse_rule(" -> prod").is_err());
    assert!((parse_percent("0.5").unwrap() - 0.5).abs() < 1e-9);
    assert!(parse_percent("-1%").is_err());
}
