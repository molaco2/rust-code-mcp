use super::*;
use rmc_graph_view::Span;
use rmc_tools_common::wire_shape::StatusFacts;

fn body_only_view(text: String) -> RenderedContextView {
    let total = text.lines().count();
    RenderedContextView {
        status: StatusFacts::of_word("ok"),
        include_coverage: false,
        diagnostics: Vec::new(),
        focus: RenderedLocation {
            scale: RenderedLocationKind::Body,
            id: None,
            item: None,
            file: Some("src/lib.rs".to_string()),
            span: Some(RenderedWireSpan::from(Span::new(0, text.len() as u32))),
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
        body: Some(RenderedBodySlice {
            file: "src/lib.rs".to_string(),
            span: RenderedWireSpan::from(Span::new(0, text.len() as u32)),
            line_start: 1,
            line_end: total as u32,
            whole: None,
            lines_page: cut_page(total, total),
            text,
        }),
        pick: None,
        steps: Vec::new(),
        page: None,
        token_cost: 0,
    }
}

#[test]
fn body_pages_reconstruct_three_hundred_lines_exactly_once() {
    let source = (1..=305)
        .map(|line| format!("line-{line:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    let expected = source.lines().map(str::to_string).collect::<Vec<_>>();
    let mut offset = 0usize;
    let mut reconstructed = Vec::new();
    loop {
        let mut view = body_only_view(source.clone());
        view.apply_body_page(offset, 47, 64 * 1024, |next| Some(next.to_string()))
            .expect("page");
        let page = view.page.as_ref().expect("body page");
        assert_eq!(page.list.as_deref(), Some("body_lines"));
        let returned = page.returned.expect("returned");
        assert_eq!(page.offset.unwrap_or(0), offset);
        let body = view.body.as_ref().expect("body");
        assert_eq!(body.line_start as usize, offset + 1);
        assert_eq!(body.line_end as usize, offset + returned);
        assert_eq!(body.lines_page.offset, page.offset);
        assert_eq!(body.lines_page.returned, page.returned);
        assert_eq!(body.lines_page.total, page.total);
        assert_eq!(body.lines_page.has_more, page.has_more);
        reconstructed.extend(body.text.lines().map(str::to_string));
        if !page.has_more {
            assert!(page.next_cursor.is_none());
            break;
        }
        offset = page
            .next_cursor
            .as_deref()
            .expect("continuation")
            .parse()
            .expect("offset cursor");
    }
    assert_eq!(reconstructed, expected);
}

#[test]
fn body_page_eof_and_utf8_ranges_are_line_based() {
    let source = "αlpha\n雪\nemoji-🦀".to_string();
    let mut middle = body_only_view(source.clone());
    middle
        .apply_body_page(1, 1, 64 * 1024, |next| Some(next.to_string()))
        .expect("utf8 page");
    let body = middle.body.as_ref().unwrap();
    assert_eq!(body.text, "雪");
    assert_eq!((body.line_start, body.line_end), (2, 2));
    let page = middle.page.as_ref().unwrap();
    assert_eq!(page.offset, Some(1));
    assert_eq!(page.returned, Some(1));

    let mut eof = body_only_view(source);
    eof.apply_body_page(3, 10, 64 * 1024, |_| None)
        .expect("EOF page");
    let page = eof.page.as_ref().unwrap();
    assert_eq!(page.returned, Some(0));
    assert_eq!(page.offset, Some(3));
    assert!(!page.has_more);
    let eof_body = eof.body.as_ref().unwrap();
    assert_eq!(eof_body.lines_page.offset, Some(3));
    assert!(!eof_body.lines_page.has_more);

    let mut invalid = body_only_view("one\ntwo".to_string());
    assert_eq!(
        invalid.apply_body_page(3, 1, 64 * 1024, |_| None),
        Err("line_offset_out_of_range")
    );
}

#[test]
fn a_body_page_gives_file_lines_and_the_body_offset() {
    // A 30-line body at file lines 70-99, as `show_body` with `line_limit: 10` reads it.
    let source = (70..=99)
        .map(|line| format!("line-{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut view = body_only_view(source.clone());
    {
        let body = view.body.as_mut().unwrap();
        body.line_start = 70;
        body.line_end = 99;
    }
    view.apply_body_page(10, 10, 64 * 1024, |next| Some(next.to_string()))
        .expect("second page");
    let body = view.body.as_ref().unwrap();
    assert_eq!(body.text.lines().next(), Some("line-80"));
    assert_eq!((body.line_start, body.line_end), (80, 89));
    let whole = body.whole.as_ref().expect("whole body metadata");
    assert_eq!((whole.line_start, whole.line_end), (70, 99));
    let start = source.find("line-80").unwrap() as u32;
    let end = source.find("\nline-90").unwrap() as u32;
    assert_eq!(body.span.as_tuple(), (start, end));
    assert_eq!(
        whole.span.expect("whole span").as_tuple(),
        (0, source.len() as u32)
    );
    let page = view.page.as_ref().unwrap();
    assert_eq!(page.offset, Some(10));
    assert_eq!(page.total, Some(30));
    assert_eq!(page.next_cursor.as_deref(), Some("20"));
}

#[test]
fn body_page_obeys_byte_cap_without_splitting_utf8_or_lines() {
    let source = "1234\n雪雪\ntail".to_string();
    let mut view = body_only_view(source);
    view.apply_body_page(0, 3, 5, |next| Some(next.to_string()))
        .expect("bounded page");
    assert_eq!(view.body.as_ref().unwrap().text, "1234");
    assert_eq!(view.page.as_ref().unwrap().returned, Some(1));
    assert!(view.page.as_ref().unwrap().has_more);
}

#[test]
fn list_page_obeys_item_and_serialized_byte_caps() {
    let mut values = vec!["aaaa".to_string(), "bbbb".to_string(), "cccc".to_string()];
    let mut pagination = None;
    page_serialized_vec(&mut values, 0, 3, 10, "trail", &mut pagination, |next| {
        Some(next.to_string())
    })
    .expect("bounded list page");
    assert_eq!(values, vec!["aaaa"]);
    let json = serde_json::to_value(pagination.expect("page")).unwrap();
    assert_eq!(json["list"], "trail");
    assert_eq!(json["returned"], 1);
    assert_eq!(json["has_more"], true);
    assert_eq!(json["next_cursor"], "1");

    let mut oversized = vec!["too-large".to_string()];
    let mut oversized_pagination = None;
    assert_eq!(
        page_serialized_vec(
            &mut oversized,
            0,
            1,
            2,
            "trail",
            &mut oversized_pagination,
            |_| None,
        ),
        Err("item_exceeds_byte_cap")
    );
}

#[test]
fn render_location_and_cluster_ids_pass_the_id_chokepoint() {
    let node = rmc_graph_model::NodeId::from_raw_bytes([0xAB; 32]);
    let hidden = RenderPolicy::default();
    let short = RenderPolicy {
        id_style: IdStyle::Short,
        ..RenderPolicy::default()
    };
    let full = RenderPolicy {
        id_style: IdStyle::Full,
        ..RenderPolicy::default()
    };
    let debug = RenderPolicy {
        debug: true,
        ..RenderPolicy::default()
    };

    let item = Location::Item(node);
    assert_eq!(render_location(&item, &hidden).id, None);
    assert_eq!(
        render_location(&item, &short).id.as_deref(),
        Some("abababab")
    );
    assert_eq!(render_location(&item, &full).id, Some(node.to_hex()));
    assert_eq!(render_location(&item, &debug).id, Some(node.to_hex()));

    // A Body location's `item` id is a NodeId emission too; file and
    // span stay visible so the location remains navigable.
    let body = Location::Body {
        item: node,
        file: "src/lib.rs".to_string(),
        span: Span::new(0, 4),
    };
    let rendered = render_location(&body, &hidden);
    assert_eq!(rendered.item, None);
    assert_eq!(rendered.file.as_deref(), Some("src/lib.rs"));
    assert!(rendered.span.is_some());
    assert_eq!(render_location(&body, &debug).item, Some(node.to_hex()));

    let cluster = ClusterId::new([0xCD; 16]);
    assert_eq!(render_cluster_id(&cluster, &hidden), None);
    assert_eq!(
        render_cluster_id(&cluster, &short).as_deref(),
        Some("cdcdcdcd")
    );
    assert_eq!(
        render_cluster_id(&cluster, &full).as_deref(),
        Some("cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd")
    );
    assert_eq!(
        render_cluster_id(&cluster, &debug).as_deref(),
        Some("cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd")
    );
}

/// A typed site with the file, span, and input-scope key of its origin.
fn typed_site(file: &str, start: u32, end: u32, scope: &str) -> serde_json::Value {
    serde_json::json!({"dispatch": "Static",
        "origin": {"file": file, "byte_start": start, "byte_end": end, "input_scope": scope}})
}

/// One direction of `read_calls`, with its input-scope table and legacy records.
fn typed_direction(sites: Vec<serde_json::Value>, scopes: &[&str]) -> serde_json::Value {
    let table: serde_json::Map<String, serde_json::Value> = scopes
        .iter()
        .map(|key| {
            (
                (*key).to_string(),
                serde_json::json!({"source": ["pkg", "app", "app", "lib", "src/lib.rs"],
                    "config": {"semantic_options": {"rmc.derive_helpers.serde": {"serde": ["serde"]}}}}),
            )
        })
        .collect();
    let legacy: Vec<serde_json::Value> = sites
        .iter()
        .map(|site| {
            serde_json::json!({"file": site["origin"]["file"],
                "byte_start": site["origin"]["byte_start"],
                "byte_end": site["origin"]["byte_end"],
                "reference_kind": "direct_call"})
        })
        .collect();
    serde_json::json!({"available_site_count": sites.len(), "returned": sites.len(),
        "truncated": false, "input_scopes": table, "legacy_record_count": legacy.len(),
        "legacy_records": legacy,
        "legacy_records_page": {"returned": legacy.len(), "total": legacy.len(), "has_more": false},
        "sites": sites})
}

/// Output-7 step 10: the input scope of the typed sites shows once, in one table, and by default
/// as its key and site count only. One shared scope leaves the per-site key out. The legacy
/// records come only with `include_coverage`; their count always comes.
#[test]
fn typed_calls_send_each_input_scope_once_and_its_config_only_on_request() {
    let outgoing = typed_direction(
        vec![
            typed_site("src/lib.rs", 10, 14, "aaaa"),
            typed_site("src/lib.rs", 20, 24, "aaaa"),
        ],
        &["aaaa"],
    );
    let incoming = typed_direction(vec![typed_site("src/lib.rs", 40, 44, "aaaa")], &["aaaa"]);

    let default = serde_json::to_value(typed_calls(outgoing.clone(), incoming.clone(), false))
        .expect("serialize typed calls");
    let entries = default["input_scopes"]["entries"]
        .as_array()
        .expect("one table");
    assert_eq!(entries.len(), 1, "{default:#}");
    assert_eq!(
        entries[0],
        serde_json::json!({"key": "aaaa", "sites": 3}),
        "{default:#}"
    );
    for direction in ["outgoing", "incoming"] {
        let calls = &default[direction];
        assert!(calls.get("input_scopes").is_none(), "{default:#}");
        assert!(calls.get("legacy_records").is_none(), "{default:#}");
        assert!(calls.get("legacy_records_page").is_none(), "{default:#}");
        assert!(
            calls["legacy_record_count"]
                .as_u64()
                .is_some_and(|count| count > 0)
        );
        for site in calls["sites"].as_array().expect("sites") {
            assert!(
                site["origin"].get("input_scope").is_none(),
                "one scope: {default:#}"
            );
        }
    }

    let full = serde_json::to_value(typed_calls(outgoing, incoming, true)).expect("serialize");
    let entry = &full["input_scopes"]["entries"][0];
    assert_eq!(entry["key"], "aaaa");
    assert_eq!(entry["sites"], 3);
    assert_eq!(entry["source"][1], "app", "{full:#}");
    assert!(entry["config"]["semantic_options"]["rmc.derive_helpers.serde"].is_object());
    assert_eq!(
        full["outgoing"]["legacy_records"].as_array().map(Vec::len),
        Some(2)
    );

    // Two scopes: each site names its own.
    let two = typed_direction(
        vec![
            typed_site("src/lib.rs", 10, 14, "aaaa"),
            typed_site("src/lib.rs", 20, 24, "bbbb"),
        ],
        &["aaaa", "bbbb"],
    );
    let two = serde_json::to_value(typed_calls(two, serde_json::json!({"sites": []}), false))
        .expect("serialize");
    let keys: Vec<_> = two["input_scopes"]["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .map(|entry| entry["key"].clone())
        .collect();
    assert_eq!(
        keys,
        vec![serde_json::json!("aaaa"), serde_json::json!("bbbb")]
    );
    assert_eq!(two["outgoing"]["sites"][1]["origin"]["input_scope"], "bbbb");
}

fn call_row(
    file: &str,
    start: u32,
    end: u32,
    callee: &str,
) -> rmc_graph_query::model::EnrichedCallSite {
    rmc_graph_query::model::EnrichedCallSite {
        caller_qualified_name: Some("app::focus".to_string()),
        caller_target_kind: Some("lib".to_string()),
        callee_qualified_name: callee.to_string(),
        callee_target_kind: Some("lib".to_string()),
        file: file.to_string(),
        start,
        end,
        category: "Other".to_string(),
        reference_kind: "direct_call".to_string(),
    }
}

/// Output-7 step 10: a call page keeps only the direction of its list, and in it the typed sites
/// and legacy records of the page rows. A site that no row lists is on the first page only.
#[test]
fn a_call_page_keeps_the_typed_sites_of_its_rows() {
    let page = |offset: usize, include_coverage: bool| {
        let mut view = body_only_view(String::new());
        view.body = None;
        let sites = vec![
            typed_site("src/lib.rs", 10, 14, "aaaa"),
            typed_site("src/lib.rs", 20, 24, "aaaa"),
            // An unresolved site that no callee row lists.
            typed_site("src/lib.rs", 30, 33, "aaaa"),
        ];
        view.callgraph = Some(RenderedCallSlice {
            callers: vec![RenderedCallRow::new(
                call_row("src/main.rs", 5, 9, "app::focus"),
                Vec::new(),
                CallRowEnd::Caller,
                None,
            )],
            callers_page: cut_page(1, 1),
            callees: vec![
                RenderedCallRow::new(
                    call_row("src/lib.rs", 10, 16, "app::a"),
                    Vec::new(),
                    CallRowEnd::Callee,
                    None,
                ),
                RenderedCallRow::new(
                    call_row("src/lib.rs", 20, 26, "app::b"),
                    Vec::new(),
                    CallRowEnd::Callee,
                    None,
                ),
            ],
            callees_page: cut_page(2, 2),
            callers_tree: None,
            callees_tree: None,
            depth: 1,
            semantic_coverage: None,
            typed_calls: Some(typed_calls(
                typed_direction(sites, &["aaaa"]),
                typed_direction(vec![typed_site("src/main.rs", 5, 9, "aaaa")], &["aaaa"]),
                include_coverage,
            )),
        });
        view.apply_call_page(CallListParam::Callees, offset, 1, 64 * 1024, |next| {
            Some(next.to_string())
        })
        .expect("call page");
        let json = serde_json::to_value(&view).expect("serialize view");
        assert_eq!(json["callgraph"]["callees_page"]["returned"], 1, "{json:#}");
        assert_eq!(json["callgraph"]["callers_page"]["returned"], 0, "{json:#}");
        json["callgraph"]["typed_calls"].clone()
    };

    // Output-9 step 7: the unresolved site does not fill the first page. The page counts it, and
    // gives it in `unresolved_sites` only with `include_coverage`.
    let first = page(0, false);
    assert!(first.get("incoming").is_none(), "{first:#}");
    let spans: Vec<_> = first["outgoing"]["sites"]
        .as_array()
        .expect("sites")
        .iter()
        .map(|site| site["origin"]["byte_start"].clone())
        .collect();
    assert_eq!(spans, vec![serde_json::json!(10)], "{first:#}");
    assert_eq!(first["outgoing"]["returned"], 1);
    assert_eq!(first["outgoing"]["unresolved_site_count"], 1, "{first:#}");
    assert!(
        first["outgoing"].get("unresolved_sites").is_none(),
        "{first:#}"
    );
    assert_eq!(first["outgoing"]["available_site_count"], 3);
    assert_eq!(first["outgoing"]["truncated"], true);
    assert_eq!(first["input_scopes"]["entries"][0]["sites"], 1, "{first:#}");

    let first_with_facts = page(0, true);
    let unresolved = first_with_facts["outgoing"]["unresolved_sites"]
        .as_array()
        .expect("unresolved sites with include_coverage");
    assert_eq!(unresolved.len(), 1, "{first_with_facts:#}");
    assert_eq!(unresolved[0]["origin"]["byte_start"], 30);
    assert_eq!(first_with_facts["input_scopes"]["entries"][0]["sites"], 2);

    let second = page(1, true);
    let sites = second["outgoing"]["sites"].as_array().expect("sites");
    assert_eq!(sites.len(), 1, "{second:#}");
    assert_eq!(sites[0]["origin"]["byte_start"], 20);
    let legacy = second["outgoing"]["legacy_records"]
        .as_array()
        .expect("legacy records");
    assert_eq!(legacy.len(), 1, "{second:#}");
    assert_eq!(legacy[0]["byte_start"], 20);
    assert_eq!(second["outgoing"]["legacy_record_count"], 3);
    assert_eq!(second["outgoing"]["legacy_records_page"]["has_more"], true);
}

/// Output-9 step 4: a gap of the Calls claim of a focus says how it touches the calls of the
/// focus. A gap inside the focus is an unproved call of the focus (a callee can be missing); any
/// other gap is an unproved call that can call the focus (a caller can be missing).
#[test]
fn a_call_gap_says_whether_it_can_hide_a_callee_or_a_caller() {
    let focus = (Some("crates/a/src/lib.rs"), Some((100, 200)));
    let relation = |file, span| call_gap_relation(file, span, focus.0, focus.1);
    assert_eq!(
        relation(Some("crates/a/src/lib.rs"), Some((120, 130))),
        "in_focus"
    );
    assert_eq!(
        relation(Some("crates/a/src/lib.rs"), Some((100, 200))),
        "in_focus"
    );
    // The same file, outside the span of the focus.
    assert_eq!(
        relation(Some("crates/a/src/lib.rs"), Some((90, 130))),
        "possible_caller"
    );
    // Another file (for example generated code in another crate).
    assert_eq!(
        relation(Some("crates/b/src/lib.rs"), Some((120, 130))),
        "possible_caller"
    );
    // A gap with no file or no span is not proved to be inside the focus.
    assert_eq!(relation(None, Some((120, 130))), "possible_caller");
    assert_eq!(
        relation(Some("crates/a/src/lib.rs"), None),
        "possible_caller"
    );
}

/// Output-9 step 7: a typed site leaves out its empty lists, gives a 16-hex type table, and leaves
/// out the content hash of its origin file; `include_coverage` keeps the table and the hash.
#[test]
fn a_typed_site_leaves_out_empty_lists_and_long_references_by_default() {
    let site = || {
        serde_json::json!({"dispatch": "Static", "adjustments": [], "candidates": [], "roles": [],
            "substitutions": [{"param": "T"}],
            "type_table": "34227532-9fdb52a9-741713de-ed9d2db7-72940577-4eabd3be-bd9df579-ffe60b84",
            "origin": {"file": "src/lib.rs", "snapshot_span": [1, 2],
                "source_revision": {"fingerprint": "8b45f031"}}})
    };
    let mut default = site();
    shape_typed_site(&mut default, false);
    for key in ["adjustments", "candidates", "roles"] {
        assert!(default.get(key).is_none(), "{key}: {default:#}");
    }
    assert_eq!(
        default["substitutions"][0]["param"], "T",
        "a non-empty list stays"
    );
    assert_eq!(default["type_table"], "342275329fdb52a9");
    assert!(
        default["origin"].get("source_revision").is_none(),
        "{default:#}"
    );

    let mut full = site();
    shape_typed_site(&mut full, true);
    assert!(
        full.get("roles").is_none(),
        "an empty list goes also with include_coverage"
    );
    assert_eq!(full["type_table"], site()["type_table"]);
    assert_eq!(full["origin"]["source_revision"]["fingerprint"], "8b45f031");
}

/// Output-9 step 7: a tree node sends its truncation flags only when they are true; a map pane
/// that the request did not ask for says nothing; the focal node visibility is the source form.
#[test]
fn stubs_are_not_sent() {
    let leaf = rmc_graph_query::model::CallGraphNode {
        fn_qualified_name: "app::leaf".to_string(),
        crate_name: Some("app".to_string()),
        callees: Vec::new(),
        truncated_at_cycle: false,
        truncated_at_depth: true,
    };
    let root = rmc_graph_query::model::CallGraphNode {
        fn_qualified_name: "app::root".to_string(),
        crate_name: Some("app".to_string()),
        callees: vec![leaf],
        truncated_at_cycle: false,
        truncated_at_depth: false,
    };
    let callees = serde_json::to_value(RenderedCalleeTree::from(&root)).expect("callee tree");
    assert!(callees.get("truncated_at_cycle").is_none(), "{callees:#}");
    assert!(callees.get("truncated_at_depth").is_none(), "{callees:#}");
    assert_eq!(
        callees["callees"][0]["truncated_at_depth"], true,
        "{callees:#}"
    );
    let callers = serde_json::to_value(RenderedCallerTree::from(&root)).expect("caller tree");
    assert!(callers.get("truncated_at_depth").is_none(), "{callers:#}");
    assert_eq!(
        callers["callers"][0]["truncated_at_depth"], true,
        "{callers:#}"
    );

    let view = serde_json::to_value(body_only_view("fn a() {}".to_string())).expect("view");
    assert!(view.get("map_pane").is_none(), "{view:#}");
    assert!(view.get("exports").is_none(), "{view:#}");
    assert!(view.get("neighbors").is_none(), "{view:#}");
    assert!(view.get("neighbors_page").is_none(), "{view:#}");

    for (raw, text) in [
        ("pub", "pub"),
        ("pub(crate)", "pub(crate)"),
        ("pub(super)", "pub(super)"),
        ("pub(in app::x)", "pub(in app::x)"),
        ("private", "private"),
    ] {
        assert_eq!(rmc_graph_view::Visibility::parse(raw).source_text(), text);
    }
}

/// output-9 step 8: when every typed site of a direction has the same compilation, the direction
/// gives it one time, and the sites leave it out. The input-scope table has no fixed `detail`
/// text (its rule is in the tool description).
#[test]
fn typed_calls_give_a_shared_compilation_once() {
    let with_compilation = |file: &str, start: u32, compilation: &str| {
        let mut site = typed_site(file, start, start + 4, "aaaa");
        site["origin"]["compilation"] =
            serde_json::json!({"qualified_name": compilation, "target_kind": "lib"});
        site
    };
    let shared = typed_direction(
        vec![
            with_compilation("src/lib.rs", 10, "app"),
            with_compilation("src/lib.rs", 20, "app"),
        ],
        &["aaaa"],
    );
    let mixed = typed_direction(
        vec![
            with_compilation("src/lib.rs", 30, "app"),
            with_compilation("src/lib.rs", 40, "other"),
        ],
        &["aaaa"],
    );
    let wire = serde_json::to_value(typed_calls(shared, mixed, false)).expect("serialize");
    assert!(wire["input_scopes"].get("detail").is_none(), "{wire:#}");
    assert_eq!(
        wire["outgoing"]["compilation"]["qualified_name"], "app",
        "{wire:#}"
    );
    for site in wire["outgoing"]["sites"].as_array().expect("sites") {
        assert!(site["origin"].get("compilation").is_none(), "{wire:#}");
    }
    assert!(wire["incoming"].get("compilation").is_none(), "{wire:#}");
    for site in wire["incoming"]["sites"].as_array().expect("sites") {
        assert!(site["origin"].get("compilation").is_some(), "{wire:#}");
    }
}

#[test]
fn importer_slot_omits_redundant_from_module() {
    use rmc_graph_view::{NavStep, NavigationTarget, Navigator, TrailKind, ViewOptions};
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['imp']\nresolver = '2'\n",
        ),
        (
            "imp/Cargo.toml",
            "[package]\nname = 'imp'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        ("imp/src/lib.rs", "pub mod def;\npub mod consumer;\n"),
        ("imp/src/def.rs", "pub struct Thing;\n"),
        ("imp/src/consumer.rs", "// line 1\nuse crate::def::Thing;\n"),
    ];
    let fixture = DeclarationsFixture::with_files("render-importer-slot", FILES);
    let nav = Navigator::new(&fixture.snapshot);
    let views = nav
        .follow_trail_views(
            NavigationTarget::QualifiedName("imp::def::Thing".into()),
            &[NavStep::FollowTrail(TrailKind::Importers)],
        )
        .expect("importers trail");
    let rendered = RenderedContextView::from_snapshot(
        views.last().unwrap(),
        &ViewOptions::default(),
        &RenderOptions::default(),
        &fixture.snapshot,
    )
    .expect("render");
    let json = serde_json::to_value(&rendered).expect("serialize");
    let row = &json["trail"][0];
    assert_eq!(row["qualified_name"], "imp::consumer", "{row:#}");
    assert_eq!(row["site"]["file"], "imp/src/consumer.rs", "{row:#}");
    assert_eq!(row["site"]["line_start"], 2, "{row:#}");
    assert!(
        row["binding"].get("from_module").is_none(),
        "importer row must omit redundant binding.from_module: {row:#}"
    );
}

#[test]
fn observe_pages_order_by_matches_actual_row_order_across_pages() {
    use rmc_graph_view::{NavStep, NavigationTarget, Navigator, TrailKind, ViewOptions};
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['ord']\nresolver = '2'\n",
        ),
        (
            "ord/Cargo.toml",
            "[package]\nname = 'ord'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "ord/src/lib.rs",
            r#"pub fn z_first() { target(); }
pub fn m_second() { target(); }
pub fn a_third() { target(); }
pub fn target() { c_callee(); a_callee(); b_callee(); }
pub fn a_callee() {}
pub fn b_callee() {}
pub fn c_callee() {}
pub enum Event {
    Zebra,
    Alpha,
    Middle,
}
"#,
        ),
    ];
    let fixture = DeclarationsFixture::with_files("render-order-by-pages", FILES);
    let nav = Navigator::new(&fixture.snapshot);
    let view_opts = ViewOptions::default();
    let render = |view: &ContextView, opts: &RenderOptions| {
        RenderedContextView::from_snapshot(view, &view_opts, opts, &fixture.snapshot)
            .expect("render")
    };
    fn page_order(p: &Option<WirePage>) -> Option<&str> {
        p.as_ref().and_then(|p| p.order_by.as_deref())
    }

    // 1. File neighbors: `source_order` (z_first, m_second, a_third).
    let file_view = nav
        .goto_target(NavigationTarget::FilePath("ord/src/lib.rs".into()))
        .expect("goto file");
    let mut small_opts = RenderOptions {
        neighbor_limit: Some(2),
        ..RenderOptions::default()
    };
    let file_rendered = render(&file_view, &small_opts);
    assert_eq!(
        page_order(&file_rendered.neighbors_page),
        Some("source_order")
    );
    let file_names: Vec<&str> = file_rendered
        .neighbors
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|n| n.qualified_name.as_str())
        .collect();
    assert_eq!(file_names, vec!["ord::z_first", "ord::m_second"]);

    // 2. Module neighbors + exports: `kind_then_declaration_or_name` and
    //    `visible_name` across limit boundary.
    let mod_view = nav
        .goto_target(NavigationTarget::QualifiedName("ord".into()))
        .expect("goto module");
    small_opts.exports_limit = Some(2);
    let mod_rendered = render(&mod_view, &small_opts);
    assert_eq!(
        page_order(&mod_rendered.neighbors_page),
        Some("kind_then_declaration_or_name")
    );
    assert_eq!(page_order(&mod_rendered.exports_page), Some("visible_name"));
    let full_mod = render(&mod_view, &RenderOptions::default());
    let export_names: Vec<&str> = full_mod
        .exports
        .as_ref()
        .expect("exports")
        .iter()
        .map(|e| e.visible_name.as_str())
        .collect();
    let mut sorted_exports = export_names.clone();
    sorted_exports.sort();
    assert_eq!(export_names, sorted_exports);

    // 3. Callers / callees pages across offset boundaries.
    let target_view = nav
        .goto_target(NavigationTarget::QualifiedName("ord::target".into()))
        .expect("goto target");
    let call_view = nav.show_callers(&target_view, 1).expect("show_callers");
    let call_opts = RenderOptions::default().for_call_paging();
    let mut p1 = render(&call_view, &call_opts);
    p1.apply_call_page(CallListParam::Callers, 0, 2, 65536, |_| None)
        .expect("page 1");
    let mut p2 = render(&call_view, &call_opts);
    p2.apply_call_page(CallListParam::Callers, 2, 2, 65536, |_| None)
        .expect("page 2");
    assert_eq!(
        page_order(&p1.page),
        Some(rmc_graph_query::model::CALL_SITES_ORDER_BY)
    );
    assert_eq!(
        p1.callgraph
            .as_ref()
            .and_then(|cg| cg.callers_page.order_by.as_deref()),
        Some(rmc_graph_query::model::CALL_SITES_ORDER_BY)
    );
    let p1_last = p1.callgraph.as_ref().unwrap().callers.last().unwrap();
    let p2_first = p2.callgraph.as_ref().unwrap().callers.first().unwrap();
    assert!(
        p1_last.site.caller_qualified_name <= p2_first.site.caller_qualified_name,
        "page 1 tail {:?} must sort <= page 2 head {:?}",
        p1_last.site.caller_qualified_name,
        p2_first.site.caller_qualified_name
    );

    // 4. Trail page across offset boundaries: `qualified_name` for callers trail.
    let trail_views = nav
        .follow_trail_views(
            NavigationTarget::QualifiedName("ord::target".into()),
            &[NavStep::FollowTrail(TrailKind::Callers)],
        )
        .expect("callers trail");
    let trail_opts = RenderOptions::default().for_trail_paging();
    let order = Some(rmc_graph_view::trail_order_by(TrailKind::Callers, false));
    let mut tp1 = render(trail_views.last().unwrap(), &trail_opts);
    tp1.apply_trail_page(order, 0, 2, 65536, |_| None)
        .expect("tp1");
    let mut tp2 = render(trail_views.last().unwrap(), &trail_opts);
    tp2.apply_trail_page(order, 2, 2, 65536, |_| None)
        .expect("tp2");
    assert_eq!(page_order(&tp1.page), Some("qualified_name"));
    assert!(tp1.trail.last().unwrap().qualified_name <= tp2.trail.first().unwrap().qualified_name);

    // 5. Body `lines_page` and `page`: `line_number`.
    let body_view = nav.show_body(&target_view).expect("show_body");
    let mut body_rendered = render(&body_view, &RenderOptions::default());
    assert_eq!(
        body_rendered
            .body
            .as_ref()
            .and_then(|b| b.lines_page.order_by.as_deref()),
        Some("line_number")
    );
    body_rendered
        .apply_body_page(0, 1, 65536, |_| None)
        .expect("body page");
    assert_eq!(page_order(&body_rendered.page), Some("line_number"));

    // 6. Enum `goto` preserves declaration order (`Zebra` before `Alpha`) and
    //    advertises `order_by == "kind_then_declaration_or_name"`.
    let enum_view = nav
        .goto_target(NavigationTarget::QualifiedName("ord::Event".into()))
        .expect("goto Event");
    let enum_opts = RenderOptions {
        neighbor_limit: Some(2),
        ..RenderOptions::default()
    };
    let enum_rendered = render(&enum_view, &enum_opts);
    assert_eq!(
        page_order(&enum_rendered.neighbors_page),
        Some("kind_then_declaration_or_name")
    );
    let variant_names: Vec<&str> = enum_rendered
        .neighbors
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|n| n.relation == rmc_graph_view::NeighborKind::EnumVariant)
        .map(|n| n.qualified_name.as_str())
        .collect();
    assert_eq!(
        variant_names,
        vec!["ord::Event::Zebra", "ord::Event::Alpha"],
        "enum variants must keep declaration order (Zebra before Alpha): {variant_names:?}"
    );
}

#[test]
fn issue_04_derived_struct_gap_never_emits_enclosing_function() {
    use rmc_graph_view::{NavigationTarget, Navigator, ViewOptions};
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"gapdemo\"]\nresolver = \"2\"\n",
        ),
        (
            "gapdemo/Cargo.toml",
            "[package]\nname = \"gapdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        ),
        (
            "gapdemo/src/lib.rs",
            r#"
#[derive(UnknownResource)]
pub struct AvatarViewMode {
    pub third_person: bool,
}

pub fn dynamic_caller() {
    missing::apply_camera_recoil();
}

pub fn apply_camera_recoil() {}
"#,
        ),
    ];
    let fixture = DeclarationsFixture::with_files("issue-04-struct-gap", FILES);
    let nav = Navigator::new(&fixture.snapshot);
    let focus = nav
        .goto_target(NavigationTarget::QualifiedName(
            "gapdemo::apply_camera_recoil".into(),
        ))
        .expect("goto apply_camera_recoil");
    let view = nav
        .show_callers_with_options(&focus, 1, None, true)
        .expect("show_callers include_references");
    // Issue 12 Part A: default show_callers keeps `{capability, state, gap_count}` and omits `gaps`.
    let default_rendered = RenderedContextView::from_snapshot(
        &view,
        &ViewOptions::default(),
        &RenderOptions::default(),
        &fixture.snapshot,
    )
    .expect("render default call coverage");
    let default_json = serde_json::to_value(&default_rendered).expect("serialize default view");
    let default_cov = &default_json["callgraph"]["semantic_coverage"];
    assert_eq!(default_cov["state"], "incomplete", "{default_cov:#}");
    assert!(
        default_cov["gap_count"].as_u64().is_some_and(|n| n >= 2),
        "default semantic_coverage must keep gap_count: {default_cov:#}"
    );
    assert!(
        default_cov.get("gaps").is_none() && default_cov.get("gaps_page").is_none(),
        "default semantic_coverage must omit gaps detail rows: {default_cov:#}"
    );

    // Issue 04 + Issue 12 Part A: both `include_coverage: true` and `detail: "debug"` emit full
    // `gaps` with Issue 04 `enclosing_item` / `enclosing_function` routing intact.
    for opts in [
        RenderOptions::from_params(&crate::params::ReadViewOptionsParams {
            include_coverage: Some(true),
            ..Default::default()
        }),
        RenderOptions::from_params(&crate::params::ReadViewOptionsParams {
            detail: Some(crate::params::ReadViewDetailParam::Full),
            ..Default::default()
        }),
    ] {
        let rendered = RenderedContextView::from_snapshot(
            &view,
            &ViewOptions::default(),
            &opts,
            &fixture.snapshot,
        )
        .expect("render detailed call coverage");
        let json = serde_json::to_value(&rendered).expect("serialize rendered view");
        let gaps = json["callgraph"]["semantic_coverage"]["gaps"]
            .as_array()
            .expect("semantic_coverage.gaps array");
        assert!(
            !gaps.is_empty(),
            "expected possible_caller gaps from derive and fn-ptr call: {json:#}"
        );

        let struct_gap = gaps
            .iter()
            .find(|gap| {
                gap["enclosing_item"]["qualified_name"].as_str() == Some("gapdemo::AvatarViewMode")
            })
            .unwrap_or_else(|| {
                panic!("expected AvatarViewMode under enclosing_item, got gaps: {gaps:#?}")
            });
        assert_eq!(struct_gap["relation"], "possible_caller");
        assert_eq!(struct_gap["reason"], "generated_macro");
        assert_eq!(struct_gap["enclosing_item"]["item_kind"], "struct");
        assert!(
            struct_gap.get("enclosing_function").is_none(),
            "struct gap must never emit enclosing_function: {struct_gap:#}"
        );
        assert!(
            gaps.iter().all(|gap| {
                gap.get("enclosing_function")
                    .and_then(|v| v["qualified_name"].as_str())
                    != Some("gapdemo::AvatarViewMode")
            }),
            "no gap may label a struct as enclosing_function: {gaps:#?}"
        );

        let fn_gap = gaps
            .iter()
            .find(|gap| {
                gap.get("enclosing_function")
                    .and_then(|v| v["qualified_name"].as_str())
                    == Some("gapdemo::dynamic_caller")
            })
            .unwrap_or_else(|| {
                panic!("expected dynamic_caller under enclosing_function, got gaps: {gaps:#?}")
            });
        assert_eq!(fn_gap["relation"], "possible_caller");
        assert!(
            fn_gap.get("enclosing_item").is_none(),
            "callable gap should not duplicate enclosing_item: {fn_gap:#}"
        );
    }
}

#[test]
fn call_coverage_prioritizes_possible_caller_gaps_and_summarizes_files() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
    let body: String = (0..14).map(|i| format!("missing::u{i}();")).collect();
    let lib_src = format!("pub fn target() {{ {body} }}\n");
    let bins: String = (1..=6)
        .map(|i| format!("[[bin]]\nname=\"z{i}\"\npath=\"src/z{i}.rs\"\n"))
        .collect();
    let cargo = format!("[package]\nname=\"cov\"\nversion=\"0.1.0\"\nedition=\"2024\"\n{bins}");
    let z_paths: Vec<String> = (1..=6).map(|i| format!("src/z{i}.rs")).collect();
    let z_src = "#[derive(Unknown)] struct D;\nfn main() {}\n";
    let mut files = vec![
        ("Cargo.toml", cargo.as_str()),
        ("src/lib.rs", lib_src.as_str()),
    ];
    files.extend(z_paths.iter().map(|p| (p.as_str(), z_src)));
    let fixture = DeclarationsFixture::with_files("call-cov-priority", &files);
    let snap = &fixture.snapshot;
    let target = snap
        .lookup_by_qualified_name("cov::target")
        .unwrap()
        .unwrap()
        .0;
    let policy = RenderPolicy::default();
    let lean = render_call_coverage(snap, target, &policy, false).unwrap();
    assert!(lean.gaps.is_none());
    assert_eq!(lean.possible_caller_gap_count, Some(6));
    assert_eq!(lean.possible_caller_files.unwrap().len(), 5);
    let full = render_call_coverage(snap, target, &policy, true).unwrap();
    let gaps = full.gaps.expect("gaps");
    assert_eq!(gaps.len(), MAX_CALL_GAP_REASONS);
    assert!(gaps[..6].iter().all(|g| g.relation == "possible_caller"));
    assert!(gaps[6..].iter().all(|g| g.relation == "in_focus"));
    assert_eq!(
        full.gaps_page.unwrap().order_by.as_deref(),
        Some("relation_then_file_then_span")
    );
}

#[test]
fn issue_22_observe_goto_emits_private_visibility_on_private_child_module() {
    use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

    let fixture = DeclarationsFixture::single_crate(
        "issue-22-obs-priv-mod",
        "obsmod",
        &[(
            "src/lib.rs",
            "mod hidden {\n    pub fn inside() {}\n}\npub mod api {}\npub(in self) fn local() {}\n",
        )],
    );
    let snap = &fixture.snapshot;
    let nav = rmc_graph_view::Navigator::new(snap);
    let render_opts = RenderOptions::default();

    let mod_id = |qname: &str| {
        snap.lookup_all_by_qualified_name(qname)
            .expect("lookup")
            .into_iter()
            .find(|(_, node)| node.kind == rmc_graph_model::NodeKind::Module)
            .expect("module node")
            .0
    };
    let render_goto = |qname: &str| {
        let view = nav
            .goto(rmc_graph_view::Location::Module(mod_id(qname)))
            .expect("goto module");
        let rendered =
            RenderedContextView::from_snapshot(&view, &ViewOptions::default(), &render_opts, snap)
                .expect("render");
        serde_json::to_value(&rendered).expect("serialize")
    };

    let hidden = render_goto("obsmod::hidden");
    assert_eq!(hidden["focal_node"]["visibility"], "private", "{hidden:#}");
    assert_eq!(
        hidden["focal_node"]["signature"], "mod hidden",
        "{hidden:#}"
    );

    let root = render_goto("obsmod");
    assert_eq!(root["focal_node"]["visibility"], "pub", "{root:#}");
    assert_eq!(
        root["focal_node"]["signature"], "pub mod obsmod",
        "{root:#}"
    );

    // Debug zoom salience normalizes `"pub(in self)"` to `"private"` (L1).
    let root_view = nav
        .goto(rmc_graph_view::Location::Module(mod_id("obsmod")))
        .expect("goto root");
    let (zoom_view, pick) = nav.zoom_in_with_pick(&root_view).expect("zoom_in");
    let mut debug_opts = RenderOptions::default();
    debug_opts.policy.debug = true;
    let mut rendered =
        RenderedContextView::from_snapshot(&zoom_view, &ViewOptions::default(), &debug_opts, snap)
            .expect("render zoom");
    rendered.set_zoom_pick(&pick, &debug_opts);
    let local_pick = rendered
        .pick
        .as_ref()
        .expect("pick")
        .candidates
        .iter()
        .find(|c| c.qualified_name == "obsmod::local")
        .expect("local candidate");
    let vis = local_pick
        .salience
        .as_ref()
        .and_then(|s| s.visibility.as_deref());
    assert_eq!(vis, Some("private"));
}

#[test]
fn issue_26_render_module_dependency_caps_order_and_strip() {
    use Verbosity::*;
    let sym = ModuleDependencySymbol {
        target_qualified: "dep::Sym".into(),
        target_kind: "Item.Struct".into(),
        import_count: 1,
        usage_count: 1,
        binding_kinds: vec!["NamedImport".into()],
    };
    let imp = EnrichedBinding {
        visible_name: "Sym".into(),
        namespace: "Type",
        kind: "NamedImport",
        visibility: "pub(in domain)".into(),
        from_module: Some("domain::id".into()),
        target: Some("dep::Sym".into()),
        target_kind: Some("Item.Struct".into()),
    };
    for (in_s, in_i, verbosity, out_s, out_i) in [
        (18, 18, Overview, 5, 0),
        (3, 0, Overview, 3, 0),
        (5, 0, Overview, 5, 0),
        (0, 5, Overview, 0, 5),
        (0, 8, Overview, 0, 5),
        (15, 15, Inspect, 15, 15),
        (18, 18, Inspect, 15, 15),
        (18, 18, Debug, 18, 18),
    ] {
        let detail = ModuleDependencyDetail {
            target_kind: "module".into(),
            target_crate: Some("dep".into()),
            import_count: in_i,
            usage_count: in_s,
            symbols: vec![sym.clone(); in_s],
            imports: vec![imp.clone(); in_i],
            self_module: in_s == 0,
        };
        let policy = RenderPolicy {
            verbosity,
            id_style: IdStyle::Hidden,
            debug: false,
        };
        let r = render_module_dependency(&detail, &policy);
        assert_eq!((r.symbols.len(), r.imports.len()), (out_s, out_i));
        assert!(
            r.imports
                .iter()
                .all(|b| b.from_module.is_none() && b.visibility == "pub(super)")
        );
        assert!(out_i > 0 || serde_json::to_value(&r).unwrap().get("imports").is_none());
        for (page, out, total, ord) in [
            (&r.symbols_page, out_s, in_s, "qualified_name"),
            (&r.imports_page, out_i, in_i, "visible_name"),
        ] {
            let Some(p) = page.as_ref() else {
                assert_eq!(out, total, "{verbosity:?} {ord}");
                continue;
            };
            let want = (Some(out), Some(total), true, Some(ord));
            assert_eq!(
                (p.returned, p.total, p.has_more, p.order_by.as_deref()),
                want
            );
            let hint = p.hint.as_deref().expect("cut page hint");
            assert!(hint.contains("detail=\"debug\""));
            assert_eq!(hint.contains("detail=\"inspect\""), verbosity == Overview);
        }
    }
}
