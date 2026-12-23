use super::*;
use crate::response_shape::{IdStyle, Verbosity};

impl RenderOptions {
    pub(super) fn policy(&self) -> &RenderPolicy {
        &self.policy
    }
}

fn view_params(detail: ReadViewDetailParam) -> ReadViewOptionsParams {
    ReadViewOptionsParams {
        detail: Some(detail),
        ..Default::default()
    }
}

fn view_params_from_wire(detail: &str) -> ReadViewOptionsParams {
    serde_json::from_value(serde_json::json!({ "detail": detail }))
        .expect("observe detail preset must deserialize")
}

#[test]
fn primary_and_legacy_wire_names_keep_identical_observe_caps_and_panes() {
    for (primary, legacy) in [
        ("overview", "minimal"),
        ("inspect", "compact"),
        ("debug", "full"),
    ] {
        let primary = RenderOptions::from_params(&view_params_from_wire(primary));
        let legacy = RenderOptions::from_params(&view_params_from_wire(legacy));
        assert_eq!(primary, legacy);
    }
}

#[test]
fn omitted_detail_render_options_apply_overview_caps() {
    // The PR-6 default flip: an omitted `detail` renders the
    // Overview defaults — every lens's focal content survives (full
    // body, capped-but-present neighbors/exports/callsites) while the
    // global panes are opt-in.
    let options = RenderOptions::from_params(&ReadViewOptionsParams::default());

    assert!(!options.include_map_pane);
    assert!(options.include_exports);
    assert!(!options.include_siblings);
    assert!(!options.include_call_trees);
    assert_eq!(options.neighbor_limit, Some(OVERVIEW_NEIGHBOR_LIMIT));
    assert_eq!(options.trail_limit, Some(OVERVIEW_TRAIL_LIMIT));
    assert_eq!(options.callsite_limit, Some(OVERVIEW_CALLSITE_LIMIT));
    assert_eq!(options.exports_limit, Some(OVERVIEW_EXPORTS_LIMIT));
    assert_eq!(options.body_line_limit, None);
    assert_eq!(options.policy.verbosity, Verbosity::Overview);
}

#[test]
fn inspect_render_options_keep_mid_caps_and_the_map_pane() {
    // `detail: inspect`: historical mid caps, but the map
    // pane is now included by default (PR-6.4 makes it opt-in only
    // below Inspect).
    let options = RenderOptions::from_params(&view_params(ReadViewDetailParam::Compact));

    assert!(options.include_map_pane);
    assert!(options.include_exports);
    assert!(options.include_siblings);
    assert!(!options.include_call_trees);
    assert_eq!(options.neighbor_limit, Some(INSPECT_NEIGHBOR_LIMIT));
    assert_eq!(options.trail_limit, Some(INSPECT_TRAIL_LIMIT));
    assert_eq!(options.callsite_limit, Some(INSPECT_CALLSITE_LIMIT));
    assert_eq!(options.exports_limit, Some(INSPECT_EXPORTS_LIMIT));
    assert_eq!(options.body_line_limit, None);
    assert_eq!(options.policy.verbosity, Verbosity::Inspect);
}

#[test]
fn debug_render_options_keep_the_uncapped_payload() {
    let options = RenderOptions::from_params(&view_params(ReadViewDetailParam::Full));

    assert!(options.include_map_pane);
    assert!(options.include_exports);
    assert!(options.include_siblings);
    assert!(options.include_call_trees);
    assert_eq!(options.neighbor_limit, None);
    assert_eq!(options.trail_limit, None);
    assert_eq!(options.callsite_limit, None);
    assert_eq!(options.exports_limit, None);
    assert_eq!(options.body_line_limit, None);
    assert_eq!(options.policy.verbosity, Verbosity::Debug);
}

/// On-point slice 1 (proposal 7.6.1): `overview` keeps the answer of each lens. It lists what
/// the default view lists and differs only by the 32-line body cut (with a cursor).
#[test]
fn explicit_overview_render_options_keep_the_answer_and_cut_the_body() {
    let options = RenderOptions::from_params(&view_params(ReadViewDetailParam::Minimal));
    let default = RenderOptions::default();

    assert!(!options.include_map_pane);
    assert!(options.include_exports);
    assert!(!options.include_siblings);
    assert!(!options.include_call_trees);
    assert_eq!(options.neighbor_limit, Some(OVERVIEW_NEIGHBOR_LIMIT));
    assert_eq!(options.trail_limit, Some(OVERVIEW_TRAIL_LIMIT));
    assert_eq!(options.callsite_limit, Some(OVERVIEW_CALLSITE_LIMIT));
    assert_eq!(options.exports_limit, Some(OVERVIEW_EXPORTS_LIMIT));
    assert_eq!(options.body_line_limit, Some(MINIMAL_BODY_LINE_LIMIT));
    assert_eq!(options.policy.verbosity, Verbosity::Overview);
    // An omitted `detail` lists the same rows, and keeps the whole body.
    assert_eq!(default.neighbor_limit, options.neighbor_limit);
    assert_eq!(default.trail_limit, options.trail_limit);
    assert_eq!(default.callsite_limit, options.callsite_limit);
    assert_eq!(default.exports_limit, options.exports_limit);
    assert_eq!(default.include_exports, options.include_exports);
    assert_eq!(default.body_line_limit, None);
}

/// On-point slice 1 (proposals 7.4.7 and 7.6.3, defect `11 I-5`): a limit above its maximum is
/// clamped with a `request_notice`, and a cut list names the option that lists more.
#[test]
fn clamped_limits_give_a_notice_and_cut_lists_give_a_hint() {
    let params = ReadViewOptionsParams {
        neighbor_limit: Some(MAX_RENDERED_LIST_LIMIT + 1),
        body_line_limit: Some(MAX_BODY_LINE_LIMIT + 1),
        ..Default::default()
    };
    let notices = RenderOptions::request_notices("goto", &params);
    let fields: Vec<&str> = notices
        .iter()
        .filter_map(|notice| notice["field"].as_str())
        .collect();
    assert_eq!(
        fields,
        [
            "request.params.neighbor_limit",
            "request.params.body_line_limit"
        ],
        "{notices:#?}"
    );
    assert!(
        notices
            .iter()
            .all(|notice| notice["kind"] == "request_notice" && notice["notice"] == "clamped")
    );
    assert_eq!(notices[1]["applied"], MAX_BODY_LINE_LIMIT);
    assert!(RenderOptions::request_notices("goto", &ReadViewOptionsParams::default()).is_empty());

    let cut = cut_page_with_limit_hint(10, 21, "neighbor_limit");
    assert_eq!(cut.hint.as_deref(), Some("neighbor_limit=21 lists all"));
    let whole = cut_page_with_limit_hint(21, 21, "neighbor_limit");
    assert!(whole.hint.is_none());
    let huge = cut_page_with_limit_hint(10, 600, "exports_limit");
    assert_eq!(
        huge.hint.as_deref(),
        Some("exports_limit=512 lists the first 512 of 600")
    );
}

#[test]
fn explicit_render_options_override_detail_preset_and_clamp_limits() {
    let params = ReadViewOptionsParams {
        detail: Some(ReadViewDetailParam::Minimal),
        include_map_pane: Some(true),
        include_exports: Some(true),
        include_siblings: Some(true),
        include_call_trees: Some(true),
        neighbor_limit: Some(MAX_RENDERED_LIST_LIMIT + 1),
        trail_limit: Some(MAX_RENDERED_LIST_LIMIT + 2),
        callsite_limit: Some(MAX_RENDERED_LIST_LIMIT + 3),
        exports_limit: Some(MAX_RENDERED_LIST_LIMIT + 4),
        body_line_limit: Some(MAX_BODY_LINE_LIMIT + 1),
        ..Default::default()
    };

    let options = RenderOptions::from_params(&params);

    assert!(options.include_map_pane);
    assert!(options.include_exports);
    assert!(options.include_siblings);
    assert!(options.include_call_trees);
    assert_eq!(options.neighbor_limit, Some(MAX_RENDERED_LIST_LIMIT));
    assert_eq!(options.trail_limit, Some(MAX_RENDERED_LIST_LIMIT));
    assert_eq!(options.callsite_limit, Some(MAX_RENDERED_LIST_LIMIT));
    assert_eq!(options.exports_limit, Some(MAX_RENDERED_LIST_LIMIT));
    assert_eq!(options.body_line_limit, Some(MAX_BODY_LINE_LIMIT));
}

#[test]
fn truncation_metadata_is_explicit_for_capped_and_complete_lists() {
    let capped = cut_page(3, 10);
    assert_eq!(capped.returned, Some(3));
    assert_eq!(capped.total, Some(10));
    assert!(capped.has_more);

    let complete = cut_page(10, 10);
    assert_eq!(complete.returned, Some(10));
    assert_eq!(complete.total, Some(10));
    assert!(!complete.has_more);

    let empty = cut_page(0, 0);
    assert_eq!(empty.returned, Some(0));
    assert_eq!(empty.total, Some(0));
    assert!(!empty.has_more);
}

fn body_slice(text: &str, start_byte: u32, line_start: u32) -> RenderedBodySlice {
    let total = text.lines().count();
    RenderedBodySlice {
        file: "src/lib.rs".to_string(),
        span: RenderedWireSpan::from(Span::new(start_byte, start_byte + text.len() as u32)),
        line_start,
        line_end: line_start + total as u32 - 1,
        whole: None,
        lines_page: cut_page(total, total),
        text: text.to_string(),
    }
}

#[test]
fn line_truncation_reports_returned_and_total_lines() {
    // A body at file lines 70-72, bytes 100..106.
    let mut body = body_slice("a\nb\nc\n", 100, 70);
    body.keep_lines(0, 2);

    assert_eq!(body.text, "a\nb");
    assert_eq!(body.returned_line_count(), 2);
    assert_eq!(body.total_line_count(), 3);
    assert_eq!(body.lines_page.offset, None);
    assert!(body.lines_page.has_more);
    assert_eq!(body.lines_page.order_by.as_deref(), Some("line_number"));
    assert!(body.is_truncated());
    assert_eq!((body.line_start, body.line_end), (70, 71));
    assert_eq!(body.span.as_tuple(), (100, 103));
    let whole = body.whole.as_ref().expect("whole body metadata");
    assert_eq!(whole.span.expect("whole span").as_tuple(), (100, 106));
    assert_eq!((whole.line_start, whole.line_end), (70, 72));
}

#[test]
fn a_body_part_gives_the_file_lines_and_bytes_of_its_text() {
    // Lines 70-73 of a file, with a CRLF line; keep the middle two lines.
    let text = "fn a() {\r\n    one();\n    two();\n}";
    let mut body = body_slice(text, 2987, 70);
    body.keep_lines(1, 2);

    assert_eq!(body.text, "    one();\n    two();");
    assert_eq!((body.line_start, body.line_end), (71, 72));
    assert_eq!(body.lines_page.offset, Some(1));
    assert_eq!(body.lines_page.returned, Some(2));
    assert_eq!(body.lines_page.total, Some(4));
    assert!(body.lines_page.has_more);
    assert_eq!(body.lines_page.order_by.as_deref(), Some("line_number"));
    assert!(body.is_truncated());
    let start = 2987 + "fn a() {\r\n".len() as u32;
    assert_eq!(
        body.span.as_tuple(),
        (start, start + "    one();\n    two();".len() as u32)
    );
    let whole = body.whole.as_ref().expect("whole body metadata");
    assert_eq!((whole.line_start, whole.line_end), (70, 73));

    // The whole body is not a part: no `whole` block.
    let mut whole_body = body_slice(text, 2987, 70);
    whole_body.keep_lines(0, 4);
    assert_eq!(whole_body.lines_page.offset, None);
    assert!(!whole_body.lines_page.has_more);
    assert!(!whole_body.is_truncated());
    assert!(whole_body.whole.is_none());
    assert_eq!((whole_body.line_start, whole_body.line_end), (70, 73));

    // The end of the body: an empty page names no line and has no further page.
    let mut empty = body_slice(text, 2987, 70);
    empty.keep_lines(4, 10);
    assert_eq!(empty.returned_line_count(), 0);
    assert_eq!(empty.lines_page.offset, Some(4));
    assert!(!empty.lines_page.has_more);
    assert!(!empty.is_truncated());
    assert!(empty.whole.is_some());
    assert_eq!((empty.line_start, empty.line_end), (74, 73));
}

#[test]
fn final_body_page_reports_offset_and_has_more_false() {
    let text = "fn a() {\r\n    one();\n    two();\n}";
    let mut final_page = body_slice(text, 2987, 70);
    final_page.keep_lines(2, 5);

    assert_eq!(final_page.text, "    two();\n}");
    assert_eq!((final_page.line_start, final_page.line_end), (72, 73));
    assert_eq!(final_page.lines_page.offset, Some(2));
    assert_eq!(final_page.lines_page.returned, Some(2));
    assert_eq!(final_page.lines_page.total, Some(4));
    assert!(!final_page.lines_page.has_more);
    assert_eq!(
        final_page.lines_page.order_by.as_deref(),
        Some("line_number")
    );
    assert!(!final_page.is_truncated());
    let whole = final_page.whole.as_ref().expect("whole body metadata");
    assert_eq!((whole.line_start, whole.line_end), (70, 73));

    // Clamped offset past total stays partial with `has_more: false`.
    let mut past_end = body_slice(text, 2987, 70);
    past_end.keep_lines(99, 5);
    assert_eq!(past_end.lines_page.offset, Some(4));
    assert_eq!(past_end.lines_page.returned, Some(0));
    assert_eq!(past_end.lines_page.total, Some(4));
    assert!(!past_end.lines_page.has_more);
    assert!(!past_end.is_truncated());
    assert!(past_end.whole.is_some());

    // Empty body is whole even when `offset > 0` clamps to 0.
    let mut zero = body_slice("", 100, 1);
    zero.keep_lines(5, 10);
    assert_eq!(zero.lines_page.offset, None);
    assert_eq!(zero.lines_page.returned, Some(0));
    assert_eq!(zero.lines_page.total, Some(0));
    assert!(!zero.lines_page.has_more);
    assert!(!zero.is_truncated());
    assert!(zero.whole.is_none());
}

fn view_with_body(body: RenderedBodySlice) -> RenderedContextView {
    RenderedContextView {
        status: StatusFacts::of_word("ok"),
        include_coverage: false,
        diagnostics: Vec::new(),
        focus: RenderedLocation {
            scale: RenderedLocationKind::Body,
            id: None,
            item: None,
            file: Some(body.file.clone()),
            span: Some(body.span),
        },
        map_pane: RenderedMapPane {
            key: None,
            current_path: None,
            scope: None,
            reused: false,
            omitted: true,
        },
        focal_node: None,
        coverage: None,
        neighbors: None,
        neighbors_page: None,
        trail: Vec::new(),
        trail_page: None,
        callgraph: None,
        exports: None,
        exports_page: None,
        body: Some(body),
        pick: None,
        steps: Vec::new(),
        page: None,
        token_cost: 0,
    }
}

#[test]
fn zero_limit_body_keeps_page_and_lines_page_has_more_in_parity() {
    let text = "fn a() {\n    one();\n    two();\n}";

    // A 0-line `body_line_limit` cut omits `page` and skips `next_cursor`.
    let mut zero_cut = body_slice(text, 100, 10);
    zero_cut.keep_lines(0, 0);
    let mut cut_view = view_with_body(zero_cut);
    let mut cursor_called = false;
    let continued = cut_view.continue_cut_body(|_| {
        cursor_called = true;
        Some("cursor".to_owned())
    });
    assert!(!continued);
    assert!(!cursor_called);
    assert!(cut_view.page.is_none());

    // Zero-limit `apply_body_page` keeps `page.has_more` and
    // `lines_page.has_more` both `false`.
    for (offset, expected_offset) in [(0, None), (2, Some(2))] {
        let mut view = view_with_body(body_slice(text, 100, 10));
        let mut next_called = false;
        view.apply_body_page(offset, 0, 64 * 1024, |_| {
            next_called = true;
            Some("cursor".to_owned())
        })
        .expect("zero-limit body page");
        assert!(!next_called);
        let page = view.page.as_ref().expect("top-level page");
        let body = view.body.as_ref().expect("body");
        assert!(!page.has_more);
        assert!(!body.lines_page.has_more);
        assert_eq!(page.offset, expected_offset);
        assert_eq!(body.lines_page.offset, expected_offset);
        assert_eq!(page.returned, Some(0));
        assert_eq!(body.lines_page.returned, Some(0));
        assert_eq!(page.total, Some(4));
        assert_eq!(body.lines_page.total, Some(4));
        assert!(body.whole.is_some());
    }
}

#[test]
fn from_params_builds_render_policy_from_detail_ids_and_debug() {
    let params = ReadViewOptionsParams {
        detail: Some(ReadViewDetailParam::Minimal),
        ids: Some(crate::params::ReadViewIdStyleParam::Short),
        debug: Some(true),
        ..Default::default()
    };

    let options = RenderOptions::from_params(&params);
    let policy = options.policy();

    assert_eq!(policy.verbosity, crate::response_shape::Verbosity::Overview);
    assert_eq!(policy.id_style, IdStyle::Short);
    assert!(policy.debug);
    assert_eq!(policy.effective_id_style(), IdStyle::Full);
}

#[test]
fn default_params_policy_hides_ids_for_every_detail_preset() {
    for detail in [
        None,
        Some(ReadViewDetailParam::Full),
        Some(ReadViewDetailParam::Compact),
        Some(ReadViewDetailParam::Minimal),
    ] {
        let options = RenderOptions::from_params(&ReadViewOptionsParams {
            detail,
            ..Default::default()
        });
        assert_eq!(
            options.policy().effective_id_style(),
            IdStyle::Hidden,
            "{detail:?}"
        );
        assert!(!options.policy().debug, "{detail:?}");
    }
}

#[test]
fn a_callers_tree_names_its_child_lists_callers() {
    let leaf = |name: &str| CallGraphNode {
        fn_qualified_name: name.to_string(),
        crate_name: Some("app".to_string()),
        callees: Vec::new(),
        truncated_at_cycle: false,
        truncated_at_depth: true,
    };
    // The view builds the reverse tree with the FE type: `callees` holds the callers.
    let tree = CallGraphNode {
        fn_qualified_name: "app::target".to_string(),
        crate_name: Some("app".to_string()),
        callees: vec![CallGraphNode {
            callees: vec![leaf("app::outer")],
            ..leaf("app::caller")
        }],
        truncated_at_cycle: false,
        truncated_at_depth: false,
    };
    let rendered = serde_json::to_value(RenderedCallerTree::from(&tree)).unwrap();
    assert_eq!(rendered["callers"][0]["qualified_name"], "app::caller");
    assert_eq!(
        rendered["callers"][0]["callers"][0]["qualified_name"],
        "app::outer"
    );
    assert!(rendered.get("callees").is_none());
    assert!(rendered["callers"][0].get("callees").is_none());
}

fn binding(name: &str, namespace: &'static str, target: &str) -> EnrichedBinding {
    EnrichedBinding {
        visible_name: name.to_string(),
        namespace,
        kind: "Declared",
        visibility: "pub".to_string(),
        from_module: Some("domain::id".to_string()),
        target: Some(target.to_string()),
        target_kind: Some("Item.Struct".to_string()),
    }
}

/// Step 11 (output-7): a name that the module binds in the type and the value namespace to the
/// same target is one export entry with both namespaces. A name with another target stays a
/// separate entry, and the first-binding order stays.
#[test]
fn exports_give_one_entry_for_each_name_with_its_namespaces() {
    let bindings = [
        binding("AgentId", "Type", "domain::id::AgentId"),
        binding("AgentId", "Value", "domain::id::AgentId"),
        binding("DomainError", "Type", "domain::error::DomainError"),
        binding("Shadowed", "Type", "domain::id::Shadowed"),
        binding("Shadowed", "Value", "domain::other::Shadowed"),
    ];
    let exports = merge_export_namespaces(&bindings);
    let names: Vec<_> = exports
        .iter()
        .map(|export| (export.visible_name.as_str(), export.namespaces.clone()))
        .collect();
    assert_eq!(
        names,
        [
            ("AgentId", vec!["Type", "Value"]),
            ("DomainError", vec!["Type"]),
            ("Shadowed", vec!["Type"]),
            ("Shadowed", vec!["Value"]),
        ]
    );
    // On-point slice 6b (changed on purpose; proposal 12, no export-row constants; defect
    // `10 I-16`): the entry sends its qualified_name and kinds, not `namespaces`, not the module
    // of the view (`from_module`), and no `visible_name` that is the last segment of its target.
    let json = serde_json::to_value(&exports[0]).unwrap();
    assert!(json.get("namespace").is_none(), "{json:#}");
    assert!(json.get("namespaces").is_none(), "{json:#}");
    assert!(json.get("from_module").is_none(), "{json:#}");
    assert!(json.get("visible_name").is_none(), "{json:#}");
    assert_eq!(json["qualified_name"], "domain::id::AgentId", "{json:#}");
    // A rename keeps its visible name.
    let renamed = merge_export_namespaces(&[binding("Alias", "Type", "domain::id::AgentId")]);
    let json = serde_json::to_value(&renamed[0]).unwrap();
    assert_eq!(json["visible_name"], "Alias", "{json:#}");
}

#[test]
fn coverage_refusal_code_keeps_the_edit_engine_json_value() {
    assert_eq!(
        serde_json::to_value(CoverageRefusalCode::IncompleteCoverage).unwrap(),
        serde_json::json!("incomplete_coverage")
    );
}

#[test]
fn gap_03_include_siblings_defaults_and_overrides_presets() {
    for detail in [None, Some(ReadViewDetailParam::Minimal)] {
        let params = ReadViewOptionsParams {
            detail,
            include_siblings: Some(true),
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&params);
        assert!(opts.include_siblings, "{detail:?}");
        assert!(opts.with_opt_in_neighbors(&params).shows_neighbors());
    }
    for detail in [ReadViewDetailParam::Compact, ReadViewDetailParam::Full] {
        let params = ReadViewOptionsParams {
            detail: Some(detail),
            include_siblings: Some(false),
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&params);
        assert!(!opts.include_siblings, "{detail:?}");
        assert!(opts.with_opt_in_neighbors(&params).shows_neighbors());
    }
    let opt_out = ReadViewOptionsParams {
        include_siblings: Some(false),
        ..Default::default()
    };
    assert!(
        !RenderOptions::from_params(&opt_out)
            .with_opt_in_neighbors(&opt_out)
            .shows_neighbors()
    );
}

#[test]
fn issue_26_with_opt_in_exports_defaults_and_overrides() {
    for detail in [None, Some(ReadViewDetailParam::Minimal)] {
        let default_params = ReadViewOptionsParams {
            detail,
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&default_params).with_opt_in_exports(&default_params);
        assert!(!opts.shows_exports(), "{detail:?}");
        assert!(opts.omits_exports_section(), "{detail:?}");
        assert_eq!(opts.exports_limit, Some(0), "{detail:?}");

        let by_flag = ReadViewOptionsParams {
            detail,
            include_exports: Some(true),
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&by_flag).with_opt_in_exports(&by_flag);
        assert!(opts.shows_exports(), "{detail:?}");
        assert!(!opts.omits_exports_section(), "{detail:?}");
        assert_eq!(opts.exports_limit, Some(OVERVIEW_EXPORTS_LIMIT));

        let by_limit = ReadViewOptionsParams {
            detail,
            exports_limit: Some(4),
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&by_limit).with_opt_in_exports(&by_limit);
        assert!(opts.shows_exports(), "{detail:?}");
        assert!(!opts.omits_exports_section(), "{detail:?}");
        assert_eq!(opts.exports_limit, Some(4));

        let zero_limit = ReadViewOptionsParams {
            detail,
            exports_limit: Some(0),
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&zero_limit).with_opt_in_exports(&zero_limit);
        assert!(!opts.shows_exports(), "{detail:?}");
        assert!(opts.omits_exports_section(), "{detail:?}");
    }

    for (detail, expected_limit) in [
        (ReadViewDetailParam::Compact, Some(INSPECT_EXPORTS_LIMIT)),
        (ReadViewDetailParam::Full, None),
    ] {
        let params = ReadViewOptionsParams {
            detail: Some(detail),
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&params).with_opt_in_exports(&params);
        assert!(opts.shows_exports(), "{detail:?}");
        assert!(!opts.omits_exports_section(), "{detail:?}");
        assert_eq!(opts.exports_limit, expected_limit, "{detail:?}");

        let explicit_off = ReadViewOptionsParams {
            detail: Some(detail),
            include_exports: Some(false),
            ..Default::default()
        };
        let opts = RenderOptions::from_params(&explicit_off).with_opt_in_exports(&explicit_off);
        assert!(!opts.shows_exports(), "{detail:?}");
        assert!(!opts.omits_exports_section(), "{detail:?}");
        assert!(!opts.include_exports, "{detail:?}");
    }
}
