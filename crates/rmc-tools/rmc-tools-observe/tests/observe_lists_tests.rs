use super::*;
use crate::observe::test_support::*;
use crate::observe::{
    ObserveParams, ObserveRequest, ReadViewOptionsParams, TrailKindParam, observe,
};
use serde_json::json;

fn paged_show_callers(
    directory: String,
    target: NavigationTargetParams,
    cursor: Option<String>,
    list: Option<CallListParam>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> ObserveParams {
    ObserveParams {
        workspace: directory,
        request: ObserveRequest::ShowCallers(ShowCallersParams {
            target,
            depth: cursor.is_none().then_some(1),
            budget: None,
            allow_stale_snapshot: None,
            cursor,
            list,
            offset,
            limit,
            caller_target_kinds: None,
            callee_target_kinds: None,
            caller_crate: None,
            include_references: None,
            view_options: ReadViewOptionsParams::default(),
        }),
    }
}

fn paged_follow_trail(
    directory: String,
    target: NavigationTargetParams,
    cursor: Option<String>,
    steps: Vec<TrailStepParam>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> ObserveParams {
    ObserveParams {
        workspace: directory,
        request: ObserveRequest::FollowTrail(FollowTrailParams {
            target,
            steps,
            budget: None,
            allow_stale_snapshot: None,
            cursor,
            offset,
            limit,
            view_options: ReadViewOptionsParams::default(),
        }),
    }
}

async fn collect_call_pages(
    directory: &str,
    runtime: &RuntimeState,
    target: NavigationTargetParams,
    list: CallListParam,
) -> (Vec<serde_json::Value>, serde_json::Value) {
    let list_name = match list {
        CallListParam::Callers => "callers",
        CallListParam::Callees => "callees",
    };
    let mut cursor = None;
    let mut collected = Vec::new();
    let last = loop {
        let initial = cursor.is_none();
        let json = observe_json(
            paged_show_callers(
                directory.to_string(),
                initial.then_some(target.clone()).unwrap_or_default(),
                cursor.take(),
                initial.then_some(list),
                initial.then_some(0),
                initial.then_some(1),
            ),
            runtime,
        )
        .await;
        let mut leak_checked = json.clone();
        leak_checked["page"]["next_cursor"] = serde_json::Value::Null;
        let mut leaks = Vec::new();
        collect_raw_id_leaks(&leak_checked, "$", &mut leaks);
        assert!(
            leaks.is_empty(),
            "paged {list_name} leaked raw ids: {leaks:?}\n{json}"
        );
        collected.extend(
            json["callgraph"][list_name]
                .as_array()
                .expect("paged call list")
                .iter()
                .cloned(),
        );
        cursor = json["page"]["next_cursor"]
            .as_str()
            .map(ToString::to_string);
        if cursor.is_none() {
            break json;
        }
    };
    (collected, last)
}

#[tokio::test]
async fn caller_and_callee_pages_reconstruct_every_synthetic_item_once() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let source_before = std::fs::read(temp.path().join("src/lib.rs")).expect("fixture source");

    for (target, list) in [
        (
            named_target("fixture::salience::zzz_distinct"),
            CallListParam::Callers,
        ),
        (named_target("fixture::caller"), CallListParam::Callees),
    ] {
        let list_name = match list {
            CallListParam::Callers => "callers",
            CallListParam::Callees => "callees",
        };
        let legacy = observe_json(
            paged_show_callers(directory.clone(), target.clone(), None, None, None, None),
            &runtime,
        )
        .await;
        assert!(
            legacy["page"].is_null(),
            "unpaged response has no top-level page: {legacy}"
        );
        let expected = legacy["callgraph"][list_name]
            .as_array()
            .expect("legacy call list")
            .clone();
        assert!(
            expected.len() > 1,
            "fixture must span multiple pages: {legacy}"
        );
        let (actual, eof) = collect_call_pages(&directory, &runtime, target, list).await;
        assert_eq!(actual, expected, "paged ordering or membership drifted");
        assert_eq!(eof["page"]["has_more"], false);
        assert!(eof["page"]["next_cursor"].is_null());
        assert_eq!(eof["page"]["total"], expected.len());
        let other = if list_name == "callers" {
            "callees"
        } else {
            "callers"
        };
        assert_eq!(
            eof["callgraph"][other]
                .as_array()
                .expect("other list")
                .len(),
            0
        );
    }

    let empty = observe_json(
        paged_show_callers(
            directory,
            callee_target(),
            None,
            Some(CallListParam::Callees),
            Some(0),
            Some(1),
        ),
        &runtime,
    )
    .await;
    assert_eq!(empty["page"]["total"], 0);
    assert_eq!(empty["page"]["returned"], 0);
    assert_eq!(empty["page"]["has_more"], false);
    assert_eq!(
        std::fs::read(temp.path().join("src/lib.rs")).expect("source after reads"),
        source_before
    );
}

#[tokio::test]
async fn trail_pages_reconstruct_every_synthetic_item_once() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let target = named_target("fixture::salience::zzz_distinct");
    let steps = vec![TrailStepParam::FollowTrail {
        kind: TrailKindParam::Callers,
        group_by_module: None,
    }];
    let legacy = observe_json(
        paged_follow_trail(
            directory.clone(),
            target.clone(),
            None,
            steps.clone(),
            None,
            None,
        ),
        &runtime,
    )
    .await;
    assert!(
        legacy["page"].is_null(),
        "unpaged response has no top-level page: {legacy}"
    );
    let expected = legacy["trail"].as_array().expect("legacy trail").clone();
    assert!(
        expected.len() > 1,
        "fixture must span multiple pages: {legacy}"
    );
    // Output-7 step 16b: `steps` records the start view and the trail step, and each callers row
    // gives its call site.
    let steps_json = legacy["steps"].as_array().expect("trail steps");
    assert_eq!(steps_json.len(), 2, "{legacy}");
    assert_eq!(steps_json[0]["lens"], "start");
    assert_eq!(steps_json[0]["index"], 0);
    assert_eq!(steps_json[1]["lens"], "follow_trail");
    assert_eq!(steps_json[1]["kind"], "callers");
    assert_eq!(steps_json[1]["result"], "trail_rows");
    assert_eq!(steps_json[1]["result_count"], expected.len());
    assert!(steps_json[1]["complete"].is_boolean(), "{legacy}");
    for row in &expected {
        assert!(row["site"]["file"].is_string(), "{row}");
        assert!(
            row["site"]["line_start"].is_u64() || row["site"]["byte_start"].is_u64(),
            "{row}"
        );
    }

    let mut cursor = None;
    let mut actual = Vec::new();
    loop {
        let initial = cursor.is_none();
        let json = observe_json(
            paged_follow_trail(
                directory.clone(),
                initial.then_some(target.clone()).unwrap_or_default(),
                cursor.take(),
                initial.then_some(steps.clone()).unwrap_or_default(),
                initial.then_some(0),
                initial.then_some(1),
            ),
            &runtime,
        )
        .await;
        let mut leak_checked = json.clone();
        leak_checked["page"]["next_cursor"] = serde_json::Value::Null;
        let mut leaks = Vec::new();
        collect_raw_id_leaks(&leak_checked, "$", &mut leaks);
        assert!(
            leaks.is_empty(),
            "paged trail leaked raw ids: {leaks:?}\n{json}"
        );
        let page = json["trail"].as_array().expect("paged trail");
        assert!(json.get("trail_page").is_none(), "{json}");
        if page.len() < expected.len() {
            assert_eq!(json["page"]["returned"], page.len());
            assert_eq!(json["page"]["total"], expected.len());
        }
        actual.extend(page.iter().cloned());
        cursor = json["page"]["next_cursor"]
            .as_str()
            .map(ToString::to_string);
        if cursor.is_none() {
            assert_eq!(json["page"]["has_more"], false);
            assert!(json["page"]["next_cursor"].is_null());
            break;
        }
    }
    assert_eq!(
        actual, expected,
        "paged trail ordering or membership drifted"
    );

    let empty = observe_json(
        paged_follow_trail(
            directory,
            callee_target(),
            None,
            vec![TrailStepParam::FollowTrail {
                kind: TrailKindParam::Callees,
                group_by_module: None,
            }],
            Some(0),
            Some(1),
        ),
        &runtime,
    )
    .await;
    assert_eq!(empty["page"]["list"], "trail");
    assert_eq!(empty["page"]["total"], 0);
    assert_eq!(empty["page"]["returned"], 0);
    assert_eq!(empty["page"]["has_more"], false);
}

#[tokio::test]
async fn list_cursor_rejects_tampering_and_graph_or_session_drift() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let first = observe_json(
        paged_show_callers(
            directory.clone(),
            named_target("fixture::salience::zzz_distinct"),
            None,
            Some(CallListParam::Callers),
            Some(0),
            Some(1),
        ),
        &runtime,
    )
    .await;
    let cursor = first["page"]["next_cursor"]
        .as_str()
        .expect("cursor")
        .to_string();

    let mut tampered = cursor.clone();
    tampered.push('0');
    let error = observe(
        paged_show_callers(
            directory.clone(),
            NavigationTargetParams::default(),
            Some(tampered),
            None,
            None,
            None,
        ),
        &runtime,
    )
    .await
    .expect_err("tampered cursor");
    assert_eq!(
        error.data.expect("structured error")["kind"],
        "cursor_invalid"
    );

    let mut payload: CallCursorPayload =
        decode_cursor(CALL_CURSOR_PREFIX, &cursor, "show_callers").unwrap();
    payload.graph_binding = "drift".to_string();
    let drifted = encode_cursor(CALL_CURSOR_PREFIX, &payload, "show_callers").unwrap();
    let error = observe(
        paged_show_callers(
            directory.clone(),
            NavigationTargetParams::default(),
            Some(drifted),
            None,
            None,
            None,
        ),
        &runtime,
    )
    .await
    .expect_err("binding drift");
    let data = error.data.expect("structured stale error");
    assert_eq!(data["kind"], "cursor_stale");
    assert_eq!(data["channel"], "graph_snapshot");
    assert_eq!(data["cause"], "graph_rebuilt", "{data}");
    let next = &data["fix"]["arguments"]["request"];
    assert_eq!(data["fix"]["arguments"]["workspace"], directory.as_str());
    assert_eq!(next["lens"], "show_callers", "{data}");
    assert!(next["params"].get("directory").is_none(), "{data}");
    assert!(next["params"]["list"].is_string(), "{data}");
    assert!(next["params"]["limit"].is_u64(), "{data}");
    assert!(next["params"].get("cursor").is_none());
}

#[test]
fn list_paging_controls_require_selectors_and_enforce_caps() {
    let mut missing_list = match paged_show_callers(
        "/tmp/ws".to_string(),
        callee_target(),
        None,
        None,
        Some(0),
        Some(1),
    )
    .request
    {
        ObserveRequest::ShowCallers(params) => params,
        _ => unreachable!(),
    };
    // 2026-12-14: paging without `list` pages the callers (with a notice), it is not refused.
    let mut notices = Vec::new();
    match parse_call_page_request_with_notices("/tmp/ws", &mut missing_list, &mut notices) {
        Ok(CallPageRequest::Initial { list, limit, .. }) => {
            assert_eq!(list, CallListParam::Callers);
            assert_eq!(limit, 1);
        }
        _ => panic!("a page without list pages the callers"),
    }
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0]["notice"], "default_applied", "{notices:?}");
    assert_eq!(notices[0]["field"], "request.params.list", "{notices:?}");

    for limit in [0, MAX_LIST_PAGE_ITEMS + 1] {
        let mut call = match paged_show_callers(
            "/tmp/ws".to_string(),
            callee_target(),
            None,
            Some(CallListParam::Callers),
            Some(0),
            Some(limit),
        )
        .request
        {
            ObserveRequest::ShowCallers(params) => params,
            _ => unreachable!(),
        };
        assert!(parse_call_page_request("/tmp/ws", &mut call).is_err());
        let mut trail = match paged_follow_trail(
            "/tmp/ws".to_string(),
            callee_target(),
            None,
            vec![TrailStepParam::FollowTrail {
                kind: TrailKindParam::Callers,
                group_by_module: None,
            }],
            Some(0),
            Some(limit),
        )
        .request
        {
            ObserveRequest::FollowTrail(params) => params,
            _ => unreachable!(),
        };
        assert!(parse_trail_page_request("/tmp/ws", &mut trail).is_err());
    }

    let mut conflict = match paged_show_callers(
        "/tmp/ws".to_string(),
        callee_target(),
        Some("cursor".to_string()),
        Some(CallListParam::Callers),
        None,
        None,
    )
    .request
    {
        ObserveRequest::ShowCallers(params) => params,
        _ => unreachable!(),
    };
    assert!(parse_call_page_request("/tmp/ws", &mut conflict).is_err());
}

/// 2026-12-14 (v7 runs): the paging options agents send are read, not refused.
/// - `list` + `callsite_limit` (p7-v7-04-T #78–#83): the cap is the page limit.
/// - `list` + `include_call_trees` with no offset/limit (p6b-v7-07-T #129/#130): the trees.
/// - trees with an explicit page: still refused, with what to send.
/// - `follow_trail` `trail_limit` with paging: the page limit; next to `limit`, not applied.
#[test]
fn agent_paging_combinations_are_read_with_notices() {
    let call = |extra: serde_json::Value| -> ShowCallersParams {
        let mut params = serde_json::json!({ "qualified_name": "fixture::callee" });
        for (key, value) in extra.as_object().expect("object") {
            params[key] = value.clone();
        }
        serde_json::from_value(params).expect("show_callers params")
    };

    let mut params = call(serde_json::json!({ "list": "callers", "callsite_limit": 100 }));
    let mut notices = Vec::new();
    match parse_call_page_request_with_notices("/ws", &mut params, &mut notices) {
        Ok(CallPageRequest::Initial { list, limit, .. }) => {
            assert_eq!(list, CallListParam::Callers);
            assert_eq!(limit, 100);
        }
        _ => panic!("list + callsite_limit pages the callers"),
    }
    assert_eq!(notices[0]["field"], "request.params.limit", "{notices:?}");
    assert!(params.view_options.callsite_limit.is_none());

    let mut params = call(serde_json::json!({ "list": "callers", "callsite_limit": 5000 }));
    let mut notices = Vec::new();
    match parse_call_page_request_with_notices("/ws", &mut params, &mut notices) {
        Ok(CallPageRequest::Initial { limit, .. }) => assert_eq!(limit, MAX_LIST_PAGE_ITEMS),
        _ => panic!("a large callsite_limit is clamped to the page maximum"),
    }
    assert!(
        notices[0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("clamped")),
        "{notices:?}"
    );

    let mut params = call(serde_json::json!({ "list": "callers", "limit": 10, "callsite_limit": 3 }));
    let mut notices = Vec::new();
    match parse_call_page_request_with_notices("/ws", &mut params, &mut notices) {
        Ok(CallPageRequest::Initial { limit, .. }) => assert_eq!(limit, 10),
        _ => panic!("limit wins over callsite_limit"),
    }
    assert_eq!(notices[0]["notice"], "not_applied", "{notices:?}");
    assert_eq!(notices[0]["field"], "request.params.callsite_limit");

    let mut params = call(serde_json::json!({
        "list": "callees", "depth": 2, "include_call_trees": true, "include_tests": true
    }));
    let mut notices = Vec::new();
    assert!(matches!(
        parse_call_page_request_with_notices("/ws", &mut params, &mut notices),
        Ok(CallPageRequest::Legacy)
    ));
    assert!(params.list.is_none());
    assert_eq!(params.view_options.include_call_trees, Some(true));
    assert_eq!(notices[0]["field"], "request.params.list", "{notices:?}");

    let mut params = call(serde_json::json!({ "list": "callers", "limit": 5, "include_call_trees": true }));
    let error = parse_call_page_request("/ws", &mut params).expect_err("trees with a page");
    let data = error.data.as_ref().expect("data");
    assert_eq!(data["kind"], "pagination_controls_conflict");
    assert_eq!(data["field"], "request.params.include_call_trees");
    assert!(error.message.contains("never paged"), "{}", error.message);

    let trail = |extra: serde_json::Value| -> FollowTrailParams {
        let mut params = serde_json::json!({
            "qualified_name": "fixture::callee",
            "steps": [{ "step": "follow_trail", "kind": "callers" }]
        });
        for (key, value) in extra.as_object().expect("object") {
            params[key] = value.clone();
        }
        serde_json::from_value(params).expect("follow_trail params")
    };
    let mut params = trail(serde_json::json!({ "offset": 0, "trail_limit": 100 }));
    let mut notices = Vec::new();
    match parse_trail_page_request_with_notices("/ws", &mut params, &mut notices) {
        Ok(TrailPageRequest::Initial { limit, .. }) => assert_eq!(limit, 100),
        _ => panic!("trail_limit sizes the page"),
    }
    assert_eq!(notices[0]["notice"], "default_applied", "{notices:?}");
    let mut params = trail(serde_json::json!({ "limit": 7, "trail_limit": 100 }));
    let mut notices = Vec::new();
    match parse_trail_page_request_with_notices("/ws", &mut params, &mut notices) {
        Ok(TrailPageRequest::Initial { limit, .. }) => assert_eq!(limit, 7),
        _ => panic!("limit wins over trail_limit"),
    }
    assert_eq!(notices[0]["field"], "request.params.trail_limit", "{notices:?}");
}

/// Output-7 step 3: every lens takes its status from the coverage of the facts it returns. The
/// synthetic fixture marks the Calls of every item complete, but it writes no Declarations keys,
/// so the neighbors of `fixture::callee` (the direct declarations of module `fixture`) are not
/// proved.
#[tokio::test]
async fn every_lens_takes_its_status_from_the_coverage_of_its_facts() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();
    let capabilities = |json: &serde_json::Value| -> Vec<serde_json::Value> {
        assert_eq!(
            json["status"],
            serde_json::json!({ "answered": true, "complete": false, "exhaustive": true }),
            "{json:#}"
        );
        let diagnostics = json["diagnostics"].as_array().expect("diagnostics");
        assert_eq!(diagnostics.len(), 1, "{json:#}");
        assert_eq!(diagnostics[0]["kind"], "coverage_incomplete");
        diagnostics[0]["capabilities"]
            .as_array()
            .expect("capabilities")
            .clone()
    };

    let goto = observe_json(
        goto_callee_with(ReadViewOptionsParams::default(), &dir),
        &runtime,
    )
    .await;
    let claims = capabilities(&goto);
    assert_eq!(claims.len(), 1, "{goto:#}");
    assert_eq!(claims[0]["capability"], "declarations");
    assert_eq!(claims[0]["scope"], "module fixture");
    assert_eq!(claims[0]["state"], "unavailable");
    assert_eq!(goto["diagnostics"][0]["lens"], "goto");

    // On-point slice 1 (proposal 7.1.4): `show_callers` and `follow_trail` list neighbors only on
    // request, so by default the neighbor list is no fact of their answer and its coverage does
    // not count. With `neighbor_limit` the list, and its claim, come back.
    let with_neighbors = |mut params: ObserveParams| {
        match &mut params.request {
            ObserveRequest::ShowCallers(lens) => lens.view_options.neighbor_limit = Some(10),
            ObserveRequest::FollowTrail(lens) => lens.view_options.neighbor_limit = Some(10),
            _ => unreachable!(),
        }
        params
    };

    // The Calls of `fixture::callee` are complete: the call slice adds no claim.
    let callers_params =
        || paged_show_callers(dir.clone(), callee_target(), None, None, None, None);
    let ok = serde_json::json!({ "answered": true, "complete": true, "exhaustive": true });
    let callers = observe_json(callers_params(), &runtime).await;
    assert_eq!(callers["status"], ok, "{callers:#}");
    assert!(callers.get("diagnostics").is_none(), "{callers:#}");
    assert!(callers.get("neighbors").is_none(), "{callers:#}");
    assert!(callers.get("neighbors_page").is_none(), "{callers:#}");
    assert_eq!(callers["callgraph"]["callers_page"]["total"], 1);
    let callers = observe_json(with_neighbors(callers_params()), &runtime).await;
    assert!(
        callers["neighbors"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{callers:#}"
    );
    let claims = capabilities(&callers);
    assert_eq!(claims.len(), 1, "{callers:#}");
    assert_eq!(claims[0]["capability"], "declarations");
    assert_eq!(callers["callgraph"]["callers_page"]["total"], 1);

    // The trail reads two views of the same module: the claim shows once, at the start view.
    let trail_params = || {
        paged_follow_trail(
            dir.clone(),
            callee_target(),
            None,
            vec![TrailStepParam::FollowTrail {
                kind: TrailKindParam::Callers,
                group_by_module: None,
            }],
            None,
            None,
        )
    };
    let trail = observe_json(trail_params(), &runtime).await;
    assert_eq!(trail["status"], ok, "{trail:#}");
    let trail = observe_json(with_neighbors(trail_params()), &runtime).await;
    let claims = capabilities(&trail);
    assert_eq!(claims.len(), 1, "{trail:#}");
    assert_eq!(claims[0]["step"], 0);
    assert_eq!(trail["diagnostics"][0]["lens"], "follow_trail");
}

/// Output-9 step 4: a test, example, or bench kind in `caller_target_kinds` names callers that the
/// default role filter removes, so it turns on that role for the request, with an advisory
/// diagnostic. The flag set to `false` with such a kind is a request error.
#[test]
fn a_test_caller_kind_turns_on_include_tests_and_a_false_flag_with_it_is_an_error() {
    let params = |kinds: Vec<CrateTargetKind>, include_tests: Option<bool>| {
        let mut params = match paged_show_callers(
            "/home/ws".to_string(),
            callee_target(),
            None,
            None,
            None,
            None,
        )
        .request
        {
            ObserveRequest::ShowCallers(params) => params,
            _ => unreachable!(),
        };
        params.caller_target_kinds = Some(kinds);
        params.view_options.include_tests = include_tests;
        params
    };

    let mut implied = params(vec![CrateTargetKind::Test, CrateTargetKind::Lib], None);
    let diagnostic = implied_caller_roles(&mut implied)
        .expect("no conflict")
        .expect("an implied-role diagnostic");
    assert_eq!(implied.view_options.include_tests, Some(true));
    assert_eq!(implied.view_options.include_examples, None);
    assert_eq!(diagnostic["kind"], "role_filter_implied");
    assert_eq!(diagnostic["enabled"], serde_json::json!(["include_tests"]));
    assert_eq!(diagnostic["target_kinds"], serde_json::json!(["test"]));

    let mut examples = params(vec![CrateTargetKind::Bench], None);
    implied_caller_roles(&mut examples).expect("no conflict");
    assert_eq!(examples.view_options.include_examples, Some(true));

    let mut explicit = params(vec![CrateTargetKind::Test], Some(true));
    assert!(
        implied_caller_roles(&mut explicit)
            .expect("no conflict")
            .is_none()
    );

    let mut conflict = params(vec![CrateTargetKind::Test], Some(false));
    assert!(implied_caller_roles(&mut conflict).is_err());

    let mut lib_only = params(vec![CrateTargetKind::Lib], None);
    assert!(
        implied_caller_roles(&mut lib_only)
            .expect("no conflict")
            .is_none()
    );
    assert_eq!(lib_only.view_options.include_tests, None);
}

#[test]
fn cursor_conflict_rejects_caller_crate_and_group_by_module_rejects_non_references() {
    let mut conflict = match paged_show_callers(
        "/tmp/ws".to_string(),
        NavigationTargetParams::default(),
        Some("cursor".to_string()),
        None,
        None,
        None,
    )
    .request
    {
        ObserveRequest::ShowCallers(params) => params,
        _ => unreachable!(),
    };
    conflict.caller_crate = Some("crate_a".to_string());
    let err = parse_call_page_request("/tmp/ws", &mut conflict)
        .expect_err("cursor + caller_crate must conflict");
    assert_eq!(
        err.data.expect("structured error")["kind"],
        "cursor_conflict"
    );

    let mut ref_conflict = match paged_show_callers(
        "/tmp/ws".to_string(),
        NavigationTargetParams::default(),
        Some("cursor".to_string()),
        None,
        None,
        None,
    )
    .request
    {
        ObserveRequest::ShowCallers(params) => params,
        _ => unreachable!(),
    };
    ref_conflict.include_references = Some(true);
    let err = parse_call_page_request("/tmp/ws", &mut ref_conflict)
        .expect_err("cursor + include_references must conflict");
    assert_eq!(
        err.data.expect("structured error")["kind"],
        "cursor_conflict"
    );

    assert!(
        navigation_step(
            0,
            TrailStepParam::FollowTrail {
                kind: TrailKindParam::Importers,
                group_by_module: Some(true),
            }
        )
        .is_err(),
        "group_by_module=true must fail on non-references trail kind"
    );
    assert!(
        navigation_step(
            0,
            TrailStepParam::FollowTrail {
                kind: TrailKindParam::References,
                group_by_module: Some(true),
            }
        )
        .is_ok(),
        "group_by_module=true must succeed on references trail kind"
    );

    // Stale cursor `next_step` for `show_callers` preserves `caller_crate`, `include_references`,
    // the role flags, and (on-point slice 1, proposal 7.5) both kinds lists and the view options.
    let payload = serde_json::json!({
        "target": { "qualified_name": "core_lib::calls::leaf_target" },
        "list": "callers",
        "depth": 2,
        "limit": 10,
        "caller_crate": "app_bin",
        "include_references": true,
        "include_tests": true,
        "caller_target_kinds": ["test"],
        "callee_target_kinds": ["lib"],
        "detail": "inspect",
    });
    let next = next_step_request("show_callers", "/ws", &payload).expect("a target, a next step");
    let params = &next["arguments"]["request"]["params"];
    assert_eq!(params["caller_crate"], "app_bin", "{next:#}");
    assert_eq!(params["include_references"], true, "{next:#}");
    assert_eq!(params["include_tests"], true, "{next:#}");
    assert_eq!(params["list"], "callers", "{next:#}");
    assert_eq!(params["depth"], 2, "{next:#}");
    assert_eq!(params["limit"], 10, "{next:#}");
    assert_eq!(params["caller_target_kinds"], json!(["test"]), "{next:#}");
    assert_eq!(params["callee_target_kinds"], json!(["lib"]), "{next:#}");
    assert_eq!(params["detail"], "inspect", "{next:#}");
    // A payload without a target gives no next step (proposal 7.7.6, defect `14 I-4`).
    assert!(next_step_request("show_callers", "/ws", &json!({ "list": "callers" })).is_none());
}

/// On-point slice 1 (proposal 7.5): one struct drives the cursor payload, the conflict list, and
/// the restart request. Every field that the payload keeps conflicts next to a cursor, and comes
/// back in the restart keys.
#[test]
fn the_call_and_trail_cursors_keep_conflict_and_restart_from_one_struct() {
    let kept = field_names(&CallListKeep::every_field());
    for field in [
        "caller_crate",
        "include_references",
        "caller_target_kinds",
        "callee_target_kinds",
        "include_tests",
        "include_examples",
        "detail",
        "include_map_pane",
        "neighbor_limit",
        "include_siblings",
        "include_coverage",
    ] {
        assert!(kept.iter().any(|name| name == field), "{field}: {kept:?}");
    }
    let restart = restart_keys("show_callers");
    for field in &kept {
        assert!(restart.contains(field), "{field} restarts: {restart:?}");
    }
    let trail_restart = restart_keys("follow_trail");
    for field in field_names(&PageViewKeep::every_field()) {
        assert!(
            trail_restart.contains(&field),
            "{field} restarts a trail: {trail_restart:?}"
        );
    }
    // Each kept field sent next to a cursor is refused, and named.
    for (field, value) in [
        ("include_tests", json!(true)),
        ("caller_target_kinds", json!(["test"])),
        ("callee_target_kinds", json!(["lib"])),
        ("include_examples", json!(false)),
        ("include_siblings", json!(true)),
        ("detail", json!("inspect")),
    ] {
        let mut params: ShowCallersParams = serde_json::from_value(json!({
            "cursor": "show-callers-v2.e30.0",
            field: value,
        }))
        .expect("params");
        let error = parse_call_page_request("/ws", &mut params).expect_err(field);
        assert_eq!(
            error.data.as_ref().expect("data")["kind"],
            "cursor_conflict"
        );
        assert!(error.message.contains(field), "{field}: {}", error.message);
    }
}

/// End-to-end tests of `show_callers` and `follow_trail` on the on-point fixture (slice 0c part 2
/// of `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use crate::observe::test_support::{
        on_point_copies, on_point_next_page, on_point_next_page_in, on_point_observe,
        on_point_observe_in, on_point_said,
    };
    use serde_json::{Value, json};

    fn data_dir(extra: Value) -> Value {
        let mut params = json!({ "qualified_name": "config::paths::data_dir" });
        for (key, value) in extra.as_object().expect("params object") {
            params[key] = value.clone();
        }
        json!({ "lens": "show_callers", "params": params })
    }

    fn trail(target: &str, step: Value, extra: Value) -> Value {
        let mut params = json!({ "qualified_name": target, "steps": [step] });
        for (key, value) in extra.as_object().expect("params object") {
            params[key] = value.clone();
        }
        json!({ "lens": "follow_trail", "params": params })
    }

    fn list(response: &Value, which: &str) -> Vec<Value> {
        response["callgraph"][which]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn callers(response: &Value) -> Vec<String> {
        list(response, "callers")
            .iter()
            .filter_map(|row| row["caller"]["qualified_name"].as_str().map(str::to_owned))
            .collect()
    }

    /// The target kinds of one call row: one `<side>.target_kind`, or a `<side>.target_kinds` set.
    fn kinds(row: &Value, side: &str) -> Vec<String> {
        let role = &row[side];
        match (&role["target_kind"], &role["target_kinds"]) {
            (_, Value::Array(kinds)) => kinds
                .iter()
                .filter_map(|kind| kind.as_str().map(str::to_owned))
                .collect(),
            (Value::String(kind), _) => vec![kind.clone()],
            _ => Vec::new(),
        }
    }

    fn row_of<'a>(rows: &'a [Value], caller: &str) -> Option<&'a Value> {
        rows.iter()
            .find(|row| row["caller"]["qualified_name"] == caller)
    }

    /// `(qualified_name, file, line)` of each trail row.
    fn trail_rows(response: &Value) -> Vec<(String, String, String)> {
        response["trail"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|row| {
                        let site = &row["site"];
                        (
                            row["qualified_name"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned(),
                            site["file"].to_string(),
                            site["line_start"].to_string(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn assert_unique<T: Ord + Clone + std::fmt::Debug>(rows: &[T]) {
        let mut unique = rows.to_vec();
        unique.sort();
        unique.dedup();
        assert_eq!(rows.len(), unique.len(), "each row once: {rows:#?}");
    }

    #[tokio::test]
    async fn positive_show_callers_with_tests_lists_both_test_callers() {
        let response = on_point_observe(data_dir(json!({ "include_tests": true }))).await;
        let names = callers(&response);
        for test in [
            "search_it::log_dir_follows_the_store_dir",
            "store::db::tests::open_default_follows_the_store_dir",
        ] {
            assert!(
                names.iter().any(|name| name == test),
                "{test}: {response:#}"
            );
        }
    }

    #[tokio::test]
    async fn defect_12_i_3_page_two_keeps_the_caller_target_kinds() {
        // `["test"]` implies include_tests, which the cursor keeps. The lost filter shows unless
        // both production callers keep their cfg(test) copy (1 in 4 per copy, root cause 6.1):
        // then the two lists are the same. So three fixture copies are read.
        for fixture in on_point_copies() {
            let filter = json!({ "caller_target_kinds": ["test"], "list": "callers", "limit": 1 });
            let first = on_point_observe_in(fixture, data_dir(filter)).await;
            let second = on_point_next_page_in(fixture, &first, "show_callers", json!({})).await;
            let total = |page: &Value| page["page"]["total"].clone();
            assert_eq!(total(&second), total(&first), "page 2: {second:#}");
            for row in list(&second, "callers") {
                assert!(
                    kinds(&row, "caller").iter().any(|kind| kind == "test"),
                    "{row:#}"
                );
            }
            assert_ne!(callers(&second), callers(&first), "no repeated row");
        }
    }

    #[tokio::test]
    async fn defect_12_i_5_depth_0_is_applied_or_rejected() {
        let response = on_point_observe(data_dir(json!({ "depth": 0 }))).await;
        let rejected = response["error"]["code"] == -32602;
        let applied = response["error"].is_null() && list(&response, "callers").is_empty();
        assert!(
            rejected || applied,
            "depth 0 gives depth-1 rows: {response:#}"
        );
    }

    #[tokio::test]
    async fn defect_12_i_10_an_unknown_caller_crate_is_rejected_with_candidates() {
        // `cli` is the package; its binary crate is `coding_agent`.
        let response = on_point_observe(data_dir(json!({ "caller_crate": "cli" }))).await;
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
        assert!(
            response["error"].to_string().contains("coding_agent"),
            "{response:#}"
        );
    }

    #[tokio::test]
    async fn defect_14_i_17_a_cursor_conflicts_with_another_include_tests() {
        let first = on_point_observe(data_dir(json!({ "list": "callers", "limit": 1 }))).await;
        let second =
            on_point_next_page(&first, "show_callers", json!({ "include_tests": true })).await;
        assert_eq!(second["error"]["code"], -32602, "{second:#}");
        assert!(
            second["error"].to_string().contains("include_tests"),
            "{second:#}"
        );
    }

    #[tokio::test]
    async fn defect_0a_12_11_page_two_keeps_the_callee_target_kinds() {
        // Its callees: DataDir::Store and data_dir (lib), and open_default of the test copy.
        let first = on_point_observe(json!({
            "lens": "show_callers",
            "params": {
                "qualified_name": "store::db::tests::open_default_follows_the_store_dir",
                "callee_target_kinds": ["lib"],
                "list": "callees",
                "limit": 1,
            }
        }))
        .await;
        let second = on_point_next_page(&first, "show_callers", json!({})).await;
        let total = |page: &Value| page["page"]["total"].clone();
        assert_eq!(total(&second), total(&first), "page 2: {second:#}");
        for row in list(&second, "callees") {
            assert_eq!(kinds(&row, "callee"), ["lib"], "{row:#}");
        }
    }

    /// On-point slice 1 (proposal 7.5, defect `0a 13-1`): page 2 of a `detail: inspect` trail
    /// keeps the view options of page 1, so it has a map pane.
    #[tokio::test]
    async fn defect_0a_13_1_page_two_of_an_inspect_trail_keeps_its_view() {
        let step = json!({ "step": "follow_trail", "kind": "references" });
        let first = on_point_observe(trail(
            "store::record::TranscriptRecord",
            step,
            json!({ "detail": "inspect", "limit": 2 }),
        ))
        .await;
        assert!(first["map_pane"].is_object(), "{first:#}");
        let second = on_point_next_page(&first, "follow_trail", json!({})).await;
        assert!(second["error"].is_null(), "{second:#}");
        assert!(
            second["map_pane"].is_object(),
            "page 2 keeps detail: inspect: {second:#}"
        );
        // A view option next to the cursor conflicts with the one that the cursor keeps.
        let conflict =
            on_point_next_page(&first, "follow_trail", json!({ "detail": "debug" })).await;
        assert_eq!(
            conflict["error"]["data"]["kind"], "cursor_conflict",
            "{conflict:#}"
        );
    }

    /// On-point slice 1 (proposal 7.7.8, defect `0a 14-8`): an empty page at the end of a list is
    /// not `truncated`.
    #[tokio::test]
    async fn defect_0a_14_8_an_empty_page_at_the_end_is_not_truncated() {
        let first = on_point_observe(data_dir(json!({ "list": "callers", "limit": 1 }))).await;
        let total = first["page"]["total"]
            .as_u64()
            .unwrap_or_else(|| panic!("a total: {first:#}"));
        let end = on_point_observe(data_dir(
            json!({ "list": "callers", "offset": total, "limit": 1 }),
        ))
        .await;
        let page = &end["page"];
        assert_eq!(page["returned"], 0, "{end:#}");
        assert_eq!(page["has_more"], false, "{end:#}");
        // Past the end, the refusal names the offset and the size (the list half of `14 I-7`).
        let past = on_point_observe(data_dir(
            json!({ "list": "callers", "offset": total + 5, "limit": 1 }),
        ))
        .await;
        let message = past["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains(&format!("offset {}", total + 5))
                && message.contains(&format!("{total} rows")),
            "{past:#}"
        );
    }

    /// On-point slice 1 (proposal 7.4.7, defect `12 I-6`): a depth above 8 is clamped with a
    /// notice.
    #[tokio::test]
    async fn defect_12_i_6_a_depth_above_8_is_clamped_with_a_notice() {
        let response = on_point_observe(data_dir(json!({ "depth": 20 }))).await;
        assert!(response["error"].is_null(), "{response:#}");
        let notice = response["diagnostics"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| {
                        row["kind"] == "request_notice" && row["field"] == "request.params.depth"
                    })
                    .cloned()
            })
            .unwrap_or_else(|| panic!("a depth notice: {response:#}"));
        assert_eq!(notice["requested"], 20, "{notice:#}");
        assert_eq!(notice["applied"], 8, "{notice:#}");
    }

    /// On-point slice 1 (proposal 7.6.3): the `next_step` of a cut call list and of a cut trail
    /// is a request that pages on from the cut, with the same total.
    #[tokio::test]
    async fn positive_the_next_step_of_a_cut_list_pages_on_from_the_cut() {
        let response = on_point_observe(json!({
            "lens": "show_callers",
            "params": {
                "qualified_name": "store::record::TranscriptRecord",
                "include_references": true,
                "callsite_limit": 3,
            }
        }))
        .await;
        let request =
            response["callgraph"]["callers_page"]["next_step"]["arguments"]["request"].clone();
        assert!(request.is_object(), "{response:#}");
        let next = on_point_observe(request).await;
        assert!(next["error"].is_null(), "{next:#}");
        assert_eq!(next["page"]["offset"], 3, "{next:#}");
        assert_eq!(
            next["page"]["total"], response["callgraph"]["callers_page"]["total"],
            "{next:#}"
        );

        let step = json!({ "step": "follow_trail", "kind": "references" });
        let unpaged = on_point_observe(trail(
            "store::record::TranscriptRecord",
            step,
            json!({ "trail_limit": 2 }),
        ))
        .await;
        let request = unpaged["trail_page"]["next_step"]["arguments"]["request"].clone();
        assert!(request.is_object(), "{unpaged:#}");
        let next = on_point_observe(request).await;
        assert!(next["error"].is_null(), "{next:#}");
        assert_eq!(next["page"]["offset"], 2, "{next:#}");
        assert_eq!(
            next["page"]["total"], unpaged["trail_page"]["total"],
            "{next:#}"
        );
    }

    #[tokio::test]
    async fn defect_13_i_1_a_callers_trail_lists_each_caller_once() {
        let step = json!({ "step": "follow_trail", "kind": "callers" });
        let response = on_point_observe(trail(
            "config::paths::data_dir",
            step,
            json!({ "limit": 50 }),
        ))
        .await;
        let rows = trail_rows(&response);
        assert!(!rows.is_empty(), "{response:#}");
        assert_unique(&rows);
    }

    #[tokio::test]
    async fn defect_13_i_3_group_by_module_gives_one_group_per_module() {
        let step = json!({ "step": "follow_trail", "kind": "references", "group_by_module": true });
        let response =
            on_point_observe(trail("store::record::TranscriptRecord", step, json!({}))).await;
        let groups: Vec<String> = trail_rows(&response).into_iter().map(|row| row.0).collect();
        assert!(
            groups.iter().any(|group| group == "agent::builder"),
            "{response:#}"
        );
        assert_unique(&groups);
    }

    #[tokio::test]
    async fn defect_12_i_1_a_production_caller_keeps_its_production_tag() {
        // Each caller has a lib (or bin) copy and a cfg(test) copy at one call site; until slice
        // 3a the list kept one at random. Three copies of the fixture order the copies
        // independently.
        for fixture in on_point_copies() {
            let response = on_point_observe_in(fixture, data_dir(json!({}))).await;
            let rows = list(&response, "callers");
            for (caller, tag) in [
                ("store::db::open_default", "lib"),
                ("coding_agent::store_dir", "bin"),
            ] {
                let row = row_of(&rows, caller).unwrap_or_else(|| panic!("{caller}: {response:#}"));
                assert_eq!(row["caller"]["target_kind"], tag, "{row:#}");
                assert_ne!(row["category"], "test", "{row:#}");
            }
        }
    }

    /// Slice 3b: the filter matches the home kinds of each caller, the kinds of its production
    /// copies, or `test` for a caller that exists only in test builds. A production call is also
    /// compiled in its cargo-test copy, so its row shows both kinds, but `["test"]` no longer keeps
    /// it: `["test"]` selects test code only, `["lib"]` library code only. (Slice 3a matched the
    /// whole union, so `["test"]` kept every production caller.)
    #[tokio::test]
    async fn defect_12_i_2_caller_target_kinds_filter_every_copy() {
        for fixture in on_point_copies() {
            let by_kind = |kinds: Value| {
                on_point_observe_in(fixture, data_dir(json!({ "caller_target_kinds": kinds })))
            };
            let bin = by_kind(json!(["bin"])).await;
            assert_eq!(callers(&bin), ["coding_agent::store_dir"], "{bin:#}");
            let test = by_kind(json!(["test"])).await;
            let mut names = callers(&test);
            names.sort();
            assert_eq!(
                names,
                [
                    "search_it::log_dir_follows_the_store_dir",
                    "store::db::tests::open_default_follows_the_store_dir",
                ],
                "{test:#}"
            );
            for row in list(&test, "callers") {
                assert_eq!(kinds(&row, "caller"), ["test"], "{row:#}");
            }
            let lib = by_kind(json!(["lib"])).await;
            let mut names = callers(&lib);
            names.sort();
            assert_eq!(
                names,
                [
                    "agent::profile::default_skills_dir",
                    "store::db::open_default"
                ],
                "{lib:#}"
            );
            for (response, caller, tag, union) in [
                (&lib, "store::db::open_default", "lib", ["lib", "test"]),
                (
                    &lib,
                    "agent::profile::default_skills_dir",
                    "lib",
                    ["lib", "test"],
                ),
                (&bin, "coding_agent::store_dir", "bin", ["bin", "test"]),
            ] {
                let rows = list(response, "callers");
                let row = row_of(&rows, caller).unwrap_or_else(|| panic!("{caller}: {response:#}"));
                assert_eq!(row["caller"]["target_kind"], tag, "{row:#}");
                assert_eq!(
                    kinds(row, "caller"),
                    union,
                    "the row shows every kind: {row:#}"
                );
            }
        }
    }

    #[tokio::test]
    async fn defect_15_i_8_no_lens_doubles_rows_per_compilation() {
        let step = json!({ "step": "follow_trail", "kind": "callers" });
        let response = on_point_observe(trail("config::paths::data_dir", step, json!({}))).await;
        assert_unique(&trail_rows(&response));
        let zoom = on_point_observe(json!({
            "lens": "zoom",
            "params": { "file": "crates/config/src/paths.rs", "direction": "in", "detail": "debug" }
        }))
        .await;
        let candidates: Vec<String> = zoom["pick"]["candidates"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        assert!(!candidates.is_empty(), "{zoom:#}");
        assert_unique(&candidates);
    }

    #[tokio::test]
    async fn defect_13_i_2_a_references_trail_applies_the_role_filter() {
        // The `cfg(test)` build of agent uses TranscriptRecord in builder.rs and streaming.rs;
        // its rows have category `Test` (test code to the role map). The fixture has no recorded
        // reference from a `#[cfg(test)]` module to a lib item of another crate: the store
        // test module names the test copy of TranscriptRecord, and the LoopbackProbe use in
        // agent::profile::tests is no reference row.
        let step = json!({ "step": "follow_trail", "kind": "references" });
        let target = "store::record::TranscriptRecord";
        let test_rows = |response: &Value| -> Vec<Value> {
            response["trail"]
                .as_array()
                .map(|rows| {
                    rows.iter()
                        .filter(|row| row["site"]["category"] == "test")
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        };
        let default = on_point_observe(trail(target, step.clone(), json!({ "limit": 50 }))).await;
        assert!(default["error"].is_null(), "{default:#}");
        assert!(
            test_rows(&default).is_empty(),
            "no test row by default: {:#?}",
            test_rows(&default)
        );
        // Slice 5b: the rows come back with include_tests, and the default says what it hid.
        let with_tests = on_point_observe(trail(
            target,
            step,
            json!({ "limit": 50, "include_tests": true }),
        ))
        .await;
        assert!(!test_rows(&with_tests).is_empty(), "{with_tests:#}");
        let total = |page: &Value| page["page"]["total"].as_u64().unwrap_or(0);
        let note = role_note(&default).unwrap_or_else(|| panic!("a role_filter note: {default:#}"));
        assert_eq!(note["unit"], "reference_sites", "{note:#}");
        assert_eq!(
            total(&default) + note["hidden"].as_u64().unwrap_or(0),
            total(&with_tests),
            "{note:#}"
        );
        assert!(role_note(&with_tests).is_none(), "{with_tests:#}");
    }

    /// The `role_filter` note of a trail response.
    fn role_note(response: &Value) -> Option<Value> {
        response["diagnostics"].as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["kind"] == "role_filter" && row["step"].is_u64())
                .cloned()
        })
    }

    fn trail_labels(response: &Value) -> Vec<String> {
        response["trail"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
            .collect()
    }

    /// Slice 5b (defect `13 I-2`, importers and `group_by_module`): `store::record::tests`
    /// (`#[cfg(test)]`) imports and uses TranscriptRecord; it is a row only with include_tests.
    #[tokio::test]
    async fn defect_13_i_2_importers_and_module_groups_apply_the_role_filter() {
        let target = "store::record::TranscriptRecord";
        for step in [
            json!({ "step": "follow_trail", "kind": "importers" }),
            json!({ "step": "follow_trail", "kind": "references", "group_by_module": true }),
        ] {
            let default =
                on_point_observe(trail(target, step.clone(), json!({ "trail_limit": 100 }))).await;
            assert!(default["error"].is_null(), "{default:#}");
            assert!(
                !trail_labels(&default)
                    .iter()
                    .any(|label| label == "store::record::tests"),
                "{default:#}"
            );
            assert!(role_note(&default).is_some(), "{default:#}");
            let with_tests = on_point_observe(trail(
                target,
                step,
                json!({ "trail_limit": 100, "include_tests": true }),
            ))
            .await;
            assert!(
                trail_labels(&with_tests)
                    .iter()
                    .any(|label| label == "store::record::tests"),
                "{with_tests:#}"
            );
        }
    }

    /// Slice 5b: the callers trail is the caller list of `show_callers`, role filter included.
    #[tokio::test]
    async fn positive_the_callers_trail_lists_the_callers_of_show_callers() {
        for extra in [json!({}), json!({ "include_tests": true })] {
            let mut lens = data_dir(extra.clone());
            lens["params"]["callsite_limit"] = json!(100);
            let mut expected = callers(&on_point_observe(lens).await);
            expected.sort();
            let mut params = extra.clone();
            params["trail_limit"] = json!(100);
            let step = json!({ "step": "follow_trail", "kind": "callers" });
            let response = on_point_observe(trail("config::paths::data_dir", step, params)).await;
            let mut rows = trail_labels(&response);
            rows.sort();
            assert_eq!(rows, expected, "{extra}: {response:#}");
        }
    }

    /// The `coverage_incomplete` capabilities of a response.
    fn claims(response: &Value) -> Vec<Value> {
        response["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| row["kind"] == "coverage_incomplete")
            .flat_map(|row| row["capabilities"].as_array().cloned().unwrap_or_default())
            .collect()
    }

    /// Slice 5b (defect `13 I-6`): the Bindings of an item are proved by the binding coverage of
    /// its module, so an importer or re-export trail of an item is not `incomplete` for
    /// "bindings unavailable".
    #[tokio::test]
    async fn defect_13_i_6_item_binding_trails_are_not_unavailable() {
        for kind in ["importers", "re_export_chain"] {
            let step = json!({ "step": "follow_trail", "kind": kind });
            let response =
                on_point_observe(trail("store::record::TranscriptRecord", step, json!({}))).await;
            assert!(response["error"].is_null(), "{response:#}");
            assert!(!trail_labels(&response).is_empty(), "{kind}: {response:#}");
            assert!(
                !claims(&response)
                    .iter()
                    .any(|claim| claim["capability"] == "bindings"
                        && claim["state"] == "unavailable"),
                "{kind}: {response:#}"
            );
        }
    }

    /// Slice 5b (defect `13 I-5`): a dependencies trail on a function is empty by definition: no
    /// Bindings claim, and a notice that says why.
    #[tokio::test]
    async fn defect_13_i_5_dependencies_of_a_function_say_why_they_are_empty() {
        let step = json!({ "step": "follow_trail", "kind": "dependencies" });
        let response = on_point_observe(trail("config::paths::data_dir", step, json!({}))).await;
        assert!(response["error"].is_null(), "{response:#}");
        assert!(
            !claims(&response)
                .iter()
                .any(|claim| claim["capability"] == "bindings"),
            "{response:#}"
        );
        let notice = response["diagnostics"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["field"] == "request.params.steps[0].kind")
                    .cloned()
            })
            .unwrap_or_else(|| panic!("a notice: {response:#}"));
        assert_eq!(notice["notice"], "not_applied", "{notice:#}");
    }

    fn step_record(response: &Value, index: usize) -> Value {
        response["steps"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["index"] == index).cloned())
            .unwrap_or_else(|| panic!("step {index}: {response:#}"))
    }

    /// Slice 5b (defect `13 I-9`): every step's result is kept. Two trail steps: the first one's
    /// rows are in its step record, the second one's at the top level.
    #[tokio::test]
    async fn defect_13_i_9_every_trail_step_keeps_its_rows() {
        let response = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "store::record::TranscriptRecord",
                "steps": [
                    { "step": "follow_trail", "kind": "references" },
                    { "step": "follow_trail", "kind": "importers" },
                ],
            }
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        let references = step_record(&response, 1);
        assert_eq!(references["result_at"], "step", "{references:#}");
        let kept = references["trail"].as_array().cloned().unwrap_or_default();
        assert!(!kept.is_empty(), "{references:#}");
        assert!(
            kept.iter().all(|row| row["relation"] == "reference"),
            "{references:#}"
        );
        assert_eq!(
            references["result_count"],
            references["trail_page"]["total"]
                .as_u64()
                .map_or(json!(kept.len()), |total| json!(total)),
            "{references:#}"
        );
        let importers = step_record(&response, 2);
        assert_eq!(importers["result_at"], "response", "{importers:#}");
        assert!(importers.get("trail").is_none(), "{importers:#}");
        let top = response["trail"].as_array().cloned().unwrap_or_default();
        assert!(!top.is_empty() && top.iter().all(|row| row["relation"] == "importer"));
    }

    /// Slice 5b (defect `13 I-9`): a body survives a later `goto` in its step record, and the
    /// status of an earlier step is carried: the claims of a kept result count.
    #[tokio::test]
    async fn defect_13_i_9_an_earlier_result_and_its_status_survive_a_goto() {
        let response = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": [
                    { "step": "show_body" },
                    { "step": "goto", "qualified_name": "store::record::TranscriptRecord" },
                ],
            }
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        let body = step_record(&response, 1);
        assert_eq!(body["result_at"], "step", "{body:#}");
        assert!(
            body["body"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("fn data_dir")),
            "{body:#}"
        );
        assert_eq!(
            step_record(&response, 0)["result_at"],
            "count_only",
            "{response:#}"
        );
        assert!(response.get("body").is_none(), "{response:#}");

        // A show_callers step before a goto: its call lists are kept, and its Calls claim
        // decides the status as it does alone.
        let alone = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": [{ "step": "show_callers", "depth": 1 }],
            }
        }))
        .await;
        let calls_alone = claims(&alone)
            .into_iter()
            .filter(|claim| claim["capability"] == "calls")
            .count();
        let then_goto = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": [
                    { "step": "show_callers", "depth": 1 },
                    { "step": "goto", "qualified_name": "store::record::TranscriptRecord" },
                ],
            }
        }))
        .await;
        let callers_step = step_record(&then_goto, 1);
        assert_eq!(callers_step["result_at"], "step", "{callers_step:#}");
        assert!(
            callers_step["callgraph"]["callers"].is_array(),
            "{callers_step:#}"
        );
        let calls_carried = claims(&then_goto)
            .into_iter()
            .filter(|claim| claim["capability"] == "calls" && claim["step"] == 1)
            .count();
        assert_eq!(calls_carried, calls_alone, "{then_goto:#}");
        if calls_alone > 0 {
            assert_eq!(
                then_goto["status"],
                json!({ "answered": true, "complete": false, "exhaustive": true }),
                "{then_goto:#}"
            );
        }
    }

    /// Slice 5b (defect `13 I-12`): a `show_callers` step honours its depth with
    /// `include_call_trees`, its own or the request's; without them a depth above 1 says so.
    #[tokio::test]
    async fn defect_13_i_12_a_show_callers_step_gives_call_trees() {
        let run = |step: Value, extra: Value| {
            on_point_observe(trail("config::paths::data_dir", step, extra))
        };
        let own = run(
            json!({ "step": "show_callers", "depth": 2, "include_call_trees": true }),
            json!({}),
        )
        .await;
        let request = run(
            json!({ "step": "show_callers", "depth": 2 }),
            json!({ "include_call_trees": true }),
        )
        .await;
        for response in [&own, &request] {
            assert!(response["error"].is_null(), "{response:#}");
            let tree = &response["callgraph"]["callers_tree"];
            assert!(tree.is_object(), "{response:#}");
            assert!(tree["callers"].is_array(), "{response:#}");
            assert_eq!(response["callgraph"]["depth"], 2, "{response:#}");
        }
        let plain = run(json!({ "step": "show_callers", "depth": 2 }), json!({})).await;
        assert!(plain["callgraph"]["callers_tree"].is_null(), "{plain:#}");
        let notice = plain["diagnostics"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["field"] == "request.params.steps[0].depth")
                    .cloned()
            })
            .unwrap_or_else(|| panic!("a notice: {plain:#}"));
        assert_eq!(notice["notice"], "not_applied", "{notice:#}");
    }

    /// Issue 05: `show_callers` with `depth: 2` and `include_call_trees: true` renders multi-level
    /// call trees without a `not_applied` notice, while `depth: 2` alone still emits the notice.
    #[tokio::test]
    async fn issue_05_show_callers_depth_requires_include_call_trees_and_works_when_enabled() {
        let with_trees =
            on_point_observe(data_dir(json!({ "depth": 2, "include_call_trees": true }))).await;
        assert!(with_trees["error"].is_null(), "{with_trees:#}");
        assert_eq!(with_trees["callgraph"]["depth"], 2, "{with_trees:#}");
        assert!(
            with_trees["callgraph"]["callers_tree"]["callers"]
                .as_array()
                .is_some_and(|callers| !callers.is_empty()),
            "depth 2 with include_call_trees must populate callers_tree: {with_trees:#}"
        );
        assert!(
            !with_trees["diagnostics"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|row| {
                    row["kind"] == "request_notice" && row["field"] == "request.params.depth"
                }),
            "depth 2 with include_call_trees must not emit a depth notice: {with_trees:#}"
        );

        let without_trees = on_point_observe(data_dir(json!({ "depth": 2 }))).await;
        assert!(without_trees["error"].is_null(), "{without_trees:#}");
        assert!(
            without_trees["callgraph"]["callers_tree"].is_null(),
            "depth 2 without include_call_trees must omit callers_tree: {without_trees:#}"
        );
        let notice = without_trees["diagnostics"]
            .as_array()
            .and_then(|rows| {
                rows.iter().find(|row| {
                    row["kind"] == "request_notice" && row["field"] == "request.params.depth"
                })
            })
            .unwrap_or_else(|| panic!("expected depth request_notice: {without_trees:#}"));
        assert_eq!(notice["notice"], "not_applied", "{notice:#}");
        assert!(
            notice["message"]
                .as_str()
                .is_some_and(|msg| msg.contains("include_call_trees: true")),
            "{notice:#}"
        );
    }

    /// Slice 5b (defect `13 I-10`): a `zoom_in` step of a trail names the rule that picked it.
    #[tokio::test]
    async fn defect_13_i_10_a_zoom_in_step_names_its_rule() {
        let response = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": [{ "step": "zoom_out" }, { "step": "zoom_in" }],
            }
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        let zoom_in = step_record(&response, 2);
        // On-point slice 6c (changed on purpose, the lean envelope): the rule by its id.
        assert_eq!(zoom_in["rule"], "most_salient_child", "{zoom_in:#}");
        assert!(
            step_record(&response, 1).get("rule").is_none(),
            "{response:#}"
        );
    }

    #[tokio::test]
    async fn defect_13_i_7_an_importer_row_names_the_file_and_line_of_its_use() {
        let step = json!({ "step": "follow_trail", "kind": "importers" });
        let response =
            on_point_observe(trail("store::record::TranscriptRecord", step, json!({}))).await;
        let rows = response["trail"].as_array().cloned().unwrap_or_default();
        assert!(!rows.is_empty(), "{response:#}");
        for row in &rows {
            let text = row.to_string();
            assert!(
                text.contains("\"file\"") && text.contains("\"line_start\""),
                "{row:#}"
            );
            assert!(
                row["binding"].get("from_module").is_none(),
                "importer row must omit redundant binding.from_module: {row:#}"
            );
        }
        for file in [
            "crates/agent/src/builder.rs",
            "crates/agent/src/turn/streaming.rs",
        ] {
            assert!(
                rows.iter().any(|row| row.to_string().contains(file)),
                "{file}: {response:#}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "on-point 12 I-7: fixed in slice 6"]
    async fn defect_12_i_7_call_tree_nodes_have_a_file_and_a_line() {
        let response =
            on_point_observe(data_dir(json!({ "depth": 3, "include_call_trees": true }))).await;
        fn nodes(node: &Value, into: &mut Vec<Value>) {
            into.push(node.clone());
            for child in node["callers"].as_array().into_iter().flatten() {
                nodes(child, into);
            }
        }
        let mut all = Vec::new();
        nodes(&response["callgraph"]["callers_tree"], &mut all);
        assert!(all.len() > 1, "{response:#}");
        for node in all.iter().skip(1) {
            assert!(
                node["file"].is_string() && node["line_start"].is_number(),
                "{node:#}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "on-point 12 I-13: fixed in slice 6"]
    async fn defect_12_i_13_type_level_uses_are_counted_or_documented() {
        // Page::records, RecordEvent::Appended, RecordList, Db::rows, AgentBuilder::history and
        // StreamEvent::Record name TranscriptRecord outside any function.
        let response = on_point_observe(json!({
            "lens": "show_callers",
            "params": { "qualified_name": "store::record::TranscriptRecord", "include_references": true }
        }))
        .await;
        let names = callers(&response);
        let counted = [
            "store::record::Page",
            "store::record::RecordEvent",
            "store::record::RecordList",
        ]
        .iter()
        .any(|owner| names.iter().any(|name| name.starts_with(owner)));
        let said = response["diagnostics"]
            .as_array()
            .is_some_and(|diagnostics| {
                diagnostics.iter().any(|diagnostic| {
                    diagnostic["kind"] != "coverage_incomplete"
                        && on_point_said(diagnostic).contains("field")
                })
            });
        assert!(counted || said, "{response:#}");
    }

    /// Final-review `04/I-5`: when a `follow_trail` `show_callers` step truncates callers at
    /// `callsite_limit`, its `callers_page` must emit a working `next_step` (paged `show_callers`)
    /// AND `status.exhaustive` must be `false` (no silent truncation claiming `exhaustive: true`).
    #[tokio::test]
    async fn review_04_i_5_trail_show_callers_cut_emits_next_step_and_marks_non_exhaustive() {
        let step = json!({ "step": "show_callers", "depth": 2 });
        let cut = on_point_observe(trail(
            "config::paths::data_dir",
            step.clone(),
            json!({ "callsite_limit": 2 }),
        ))
        .await;
        let shaped = cut;
        let callers_page = &shaped["callgraph"]["callers_page"];
        assert_eq!(callers_page["has_more"], true, "{shaped:#}");
        assert_eq!(callers_page["returned"], 2, "{shaped:#}");
        assert!(
            callers_page["total"]
                .as_u64()
                .is_some_and(|total| total > 2),
            "{shaped:#}"
        );
        let next_step = callers_page
            .get("next_step")
            .expect("cut trail show_callers step must emit next_step");
        assert_eq!(next_step["tool"], "observe", "{next_step:#}");
        assert_eq!(
            next_step["arguments"]["request"]["lens"], "show_callers",
            "{next_step:#}"
        );
        assert_eq!(
            next_step["arguments"]["request"]["params"]["list"], "callers",
            "{next_step:#}"
        );
        assert_eq!(
            next_step["arguments"]["request"]["params"]["offset"], 2,
            "{next_step:#}"
        );
        // `status_facts` (hoisted to `status` in v2 wire shape) must report `exhaustive: false`.
        assert_eq!(
            shaped["status"]["exhaustive"], false,
            "cut non-paged trail show_callers step must set exhaustive=false: {shaped:#}"
        );

        // Following `next_step` returns the remaining callers cleanly.
        let rest = on_point_observe(next_step["arguments"]["request"].clone()).await;
        assert!(
            !callers(&rest).is_empty(),
            "following next_step must return the remaining callers: {rest:#}"
        );

        // Uncut `show_callers` step keeps `has_more: false` and `exhaustive: true`.
        let uncut = on_point_observe(trail(
            "config::paths::data_dir",
            step,
            json!({ "callsite_limit": 50 }),
        ))
        .await;
        let uncut_shaped = uncut;
        assert_eq!(
            uncut_shaped["callgraph"]["callers_page"]["has_more"], false,
            "{uncut_shaped:#}"
        );
        assert_eq!(
            uncut_shaped["status"]["exhaustive"], true,
            "uncut trail show_callers step stays exhaustive=true: {uncut_shaped:#}"
        );
    }

    #[tokio::test]
    async fn follow_trail_reports_exact_failing_step_index_across_repeated_steps() {
        // 3rd zoom_out fails -> request.params.steps[2].step (root module -> crate -> workspace -> err)
        let zoom_out_err = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config",
                "steps": [
                    { "step": "zoom_out" },
                    { "step": "zoom_out" },
                    { "step": "zoom_out" }
                ]
            }
        }))
        .await;
        assert_eq!(
            zoom_out_err["error"]["data"]["kind"], "invalid_scale_move",
            "{zoom_out_err:#}"
        );
        assert_eq!(
            zoom_out_err["error"]["data"]["field"], "request.params.steps[2].step",
            "{zoom_out_err:#}"
        );

        // 2nd zoom_in fails -> request.params.steps[1].step (item -> body -> fails)
        let zoom_in_err = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": [
                    { "step": "zoom_in" },
                    { "step": "zoom_in" }
                ]
            }
        }))
        .await;
        assert_eq!(
            zoom_in_err["error"]["data"]["kind"], "invalid_scale_move",
            "{zoom_in_err:#}"
        );
        assert_eq!(
            zoom_in_err["error"]["data"]["field"], "request.params.steps[1].step",
            "{zoom_in_err:#}"
        );

        // 2nd goto fails -> request.params.steps[1].qualified_name
        let goto_err = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": [
                    { "step": "goto", "qualified_name": "config::paths" },
                    { "step": "goto", "qualified_name": "config::no_such_item" }
                ]
            }
        }))
        .await;
        assert_eq!(
            goto_err["error"]["data"]["kind"], "unresolved_name",
            "{goto_err:#}"
        );
        assert_eq!(
            goto_err["error"]["data"]["field"], "request.params.steps[1].qualified_name",
            "{goto_err:#}"
        );

        // Start target failure must report request.params.qualified_name, not steps[0].qualified_name
        let start_err = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::missing_start",
                "steps": [
                    { "step": "goto", "qualified_name": "config::missing_start" }
                ]
            }
        }))
        .await;
        assert_eq!(
            start_err["error"]["data"]["kind"], "unresolved_name",
            "{start_err:#}"
        );
        assert_eq!(
            start_err["error"]["data"]["field"], "request.params.qualified_name",
            "{start_err:#}"
        );
    }

    #[tokio::test]
    async fn paged_show_callers_conflict_reports_exact_supplied_field() {
        let err = on_point_observe(json!({
            "lens": "show_callers",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "list": "callers",
                "limit": 5,
                "include_call_trees": true
            }
        }))
        .await;
        assert_eq!(
            err["error"]["data"]["kind"], "pagination_controls_conflict",
            "{err:#}"
        );
        assert_eq!(
            err["error"]["data"]["field"], "request.params.include_call_trees",
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn consecutive_callers_trail_steps_climb_and_page() {
        let steps = json!([
            { "step": "follow_trail", "kind": "callers" },
            { "step": "follow_trail", "kind": "callers" }
        ]);
        let climbed = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": steps,
            }
        }))
        .await;
        assert!(climbed["error"].is_null(), "{climbed:#}");
        let step1 = step_record(&climbed, 1);
        let step2 = step_record(&climbed, 2);
        assert_eq!(step1["result_at"], "step", "{step1:#}");
        assert!(step1.get("hop").is_none(), "hop 1 must omit hop: {step1:#}");
        assert!(
            step1["trail"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty()),
            "hop 1 kept in steps[1].trail: {step1:#}"
        );
        assert_eq!(step2["hop"], 2, "hop 2 must emit hop: 2: {step2:#}");
        assert_eq!(step2["result_at"], "response", "{step2:#}");

        let hop2_rows = climbed["trail"].as_array().expect("hop 2 trail rows");
        assert!(
            !hop2_rows.is_empty(),
            "data_dir has hop-2 callers: {climbed:#}"
        );
        for row in hop2_rows {
            assert!(
                row["site"]["callee"]["qualified_name"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
                "hop 2 row must carry site.callee.qualified_name: {row:#}"
            );
        }

        // Paged climbing issues `follow-trail-v3` cursors and pages deterministically.
        let p1 = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "steps": steps,
                "offset": 0,
                "limit": 1,
            }
        }))
        .await;
        assert!(p1["error"].is_null(), "{p1:#}");
        assert_eq!(p1["page"]["order_by"], "qualified_name", "{p1:#}");
        if p1["page"]["has_more"] == true {
            let cursor = p1["page"]["next_cursor"]
                .as_str()
                .expect("follow-trail-v3 cursor");
            assert!(
                cursor.starts_with("follow-trail-v3."),
                "trail cursor must use follow-trail-v3 prefix: {cursor}"
            );
            let p2 = on_point_observe(json!({
                "lens": "follow_trail",
                "params": { "cursor": cursor }
            }))
            .await;
            assert!(p2["error"].is_null(), "{p2:#}");
            assert_eq!(p2["page"]["offset"], 1, "{p2:#}");
            assert_eq!(p2["page"]["order_by"], "qualified_name", "{p2:#}");
        }
    }

    #[tokio::test]
    async fn pre_upgrade_v2_trail_cursor_is_rejected_with_replay_fix() {
        let v2_cursor = crate::observe::body::encode_cursor(
            "follow-trail-v2",
            &json!({
                "version": 2,
                "target": { "qualified_name": "config::paths::data_dir" },
                "steps": [
                    { "step": "follow_trail", "kind": "callers" },
                    { "step": "follow_trail", "kind": "callers" }
                ],
                "graph_binding": "0000000000000000",
                "next_offset": 1,
                "limit": 2
            }),
            "follow_trail",
        )
        .expect("encode v2 cursor");
        let err = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "cursor": v2_cursor }
        }))
        .await;
        let data = &err["error"]["data"];
        assert_eq!(data["kind"], "cursor_stale", "{err:#}");
        assert_eq!(data["cause"], "cursor_format_old", "{err:#}");
        let fix = &data["fix"];
        assert_eq!(fix["tool"], "observe", "{err:#}");
        assert_eq!(
            fix["arguments"]["request"]["lens"], "follow_trail",
            "{err:#}"
        );
        assert_eq!(
            fix["arguments"]["request"]["params"]["qualified_name"], "config::paths::data_dir",
            "{err:#}"
        );
        assert!(
            fix["arguments"]["request"]["params"]
                .get("cursor")
                .is_none(),
            "replay fix must omit stale cursor: {fix:#}"
        );
        // Execute the replay fix against the live fixture to prove it succeeds at offset 0.
        let replayed = on_point_observe(fix["arguments"]["request"].clone()).await;
        assert!(
            replayed["error"].is_null(),
            "replay fix must succeed: {replayed:#}"
        );
        assert!(
            replayed["page"].get("offset").is_none(),
            "replay fix must restart at offset 0: {replayed:#}"
        );
    }

    #[tokio::test]
    async fn cfg_test_call_inside_production_fn_agrees_across_show_callers_and_climbing_trail() {
        let fixture = rmc_tools_test_support::on_point_fixture::off_runtime(|| {
            let copy = rmc_tools_test_support::on_point_fixture::OnPoint::copy("cfg-test-in-prod");
            let mut src = copy.read("crates/config/src/paths.rs");
            src.push_str(
                "\npub fn outer_mixed_caller() -> u32 {\n    prod_mixed_fn()\n}\n\n\
                 pub fn prod_mixed_fn() -> u32 {\n    #[cfg(test)]\n    mixed_tests::record_hook();\n    42\n}\n\n\
                 #[cfg(test)]\npub mod mixed_tests {\n    pub fn record_hook() {}\n}\n",
            );
            copy.write("crates/config/src/paths.rs", &src);
            copy.publish();
            copy
        });

        let target = "config::paths::mixed_tests::record_hook";

        // Default (`include_tests: false`): excluded in show_callers AND both hops of follow_trail.
        let show_default = on_point_observe_in(
            &fixture,
            json!({
                "lens": "show_callers",
                "params": { "qualified_name": target }
            }),
        )
        .await;
        assert!(show_default["error"].is_null(), "{show_default:#}");
        assert!(
            callers(&show_default).is_empty(),
            "show_callers default must exclude cfg(test) call inside prod_mixed_fn: {show_default:#}"
        );
        assert!(
            show_default["diagnostics"]
                .as_array()
                .is_some_and(|diags| diags.iter().any(|d| {
                    d["kind"] == "role_filter"
                        && d["by_role"]["test"].as_u64().is_some_and(|n| n >= 1)
                })),
            "role_filter diagnostic must count test caller site: {show_default:#}"
        );

        let steps = json!([
            { "step": "follow_trail", "kind": "callers" },
            { "step": "follow_trail", "kind": "callers" }
        ]);
        let trail_default = on_point_observe_in(
            &fixture,
            json!({
                "lens": "follow_trail",
                "params": {
                    "qualified_name": target,
                    "steps": steps,
                }
            }),
        )
        .await;
        assert!(trail_default["error"].is_null(), "{trail_default:#}");
        assert_eq!(
            step_record(&trail_default, 1)["result_count"],
            0,
            "hop 1 must exclude cfg(test) call inside prod_mixed_fn: {trail_default:#}"
        );
        assert_eq!(
            step_record(&trail_default, 2)["result_count"],
            0,
            "hop 2 must be empty when hop 1 admitted zero callers: {trail_default:#}"
        );
        assert!(
            trail_default["diagnostics"]
                .as_array()
                .is_some_and(|diags| diags.iter().any(|d| {
                    d["kind"] == "role_filter"
                        && d["by_role"]["test"].as_u64().is_some_and(|n| n >= 1)
                })),
            "trail role_filter diagnostic must count hidden test site: {trail_default:#}"
        );

        // With `include_tests: true`: admitted in show_callers, admitted at hop 1, and climbed at hop 2.
        let show_tests = on_point_observe_in(
            &fixture,
            json!({
                "lens": "show_callers",
                "params": {
                    "qualified_name": target,
                    "include_tests": true,
                }
            }),
        )
        .await;
        assert!(show_tests["error"].is_null(), "{show_tests:#}");
        assert_eq!(callers(&show_tests), vec!["config::paths::prod_mixed_fn"]);

        let trail_tests = on_point_observe_in(
            &fixture,
            json!({
                "lens": "follow_trail",
                "params": {
                    "qualified_name": target,
                    "include_tests": true,
                    "steps": steps,
                }
            }),
        )
        .await;
        assert!(trail_tests["error"].is_null(), "{trail_tests:#}");
        assert_eq!(
            step_record(&trail_tests, 1)["trail"][0]["qualified_name"],
            "config::paths::prod_mixed_fn",
            "{trail_tests:#}"
        );
        assert_eq!(
            trail_tests["trail"][0]["qualified_name"], "config::paths::outer_mixed_caller",
            "{trail_tests:#}"
        );
        assert_eq!(
            trail_tests["trail"][0]["site"]["callee"]["qualified_name"],
            "config::paths::prod_mixed_fn",
            "{trail_tests:#}"
        );
    }

    #[tokio::test]
    async fn issue_12_defaults_trim_call_gaps_and_unrequested_neighbors() {
        let target = "config::paths::data_dir";

        // Part A: default show_callers keeps `{capability, state, gap_count}` and omits `gaps`.
        let default_callers = on_point_observe(json!({
            "lens": "show_callers",
            "params": { "qualified_name": target }
        }))
        .await;
        let cov = &default_callers["callgraph"]["semantic_coverage"];
        assert_eq!(cov["state"], "incomplete", "{cov:#}");
        assert_eq!(cov["gap_count"], 6, "{cov:#}");
        assert!(
            cov.get("gaps").is_none() && cov.get("gaps_page").is_none(),
            "{cov:#}"
        );

        for params in [
            json!({ "qualified_name": target, "include_coverage": true }),
            json!({ "qualified_name": target, "detail": "debug" }),
        ] {
            let resp = on_point_observe(json!({ "lens": "show_callers", "params": params })).await;
            let detailed = &resp["callgraph"]["semantic_coverage"];
            assert_eq!(detailed["gap_count"], 6, "{detailed:#}");
            assert_eq!(
                detailed["gaps"].as_array().map(Vec::len),
                Some(6),
                "{detailed:#}"
            );
        }

        // Part B: show_body, show_callers, and follow_trail omit unrequested `neighbors` +
        // `neighbors_page`, and still emit both when `neighbor_limit` opts in and cuts the list.
        let lenses = [
            ("show_body", json!({ "qualified_name": target })),
            ("show_callers", json!({ "qualified_name": target })),
            (
                "follow_trail",
                json!({
                    "qualified_name": target,
                    "steps": [{ "step": "follow_trail", "kind": "callers" }]
                }),
            ),
        ];
        for (lens, base_params) in lenses {
            let default_resp =
                on_point_observe(json!({ "lens": lens, "params": base_params })).await;
            assert!(
                default_resp.get("neighbors").is_none()
                    && default_resp.get("neighbors_page").is_none(),
                "{lens} default must omit neighbors and neighbors_page: {default_resp:#}"
            );

            let mut opt_in = base_params.clone();
            opt_in["neighbor_limit"] = json!(1);
            opt_in["include_siblings"] = json!(true);
            let with_neighbors = on_point_observe(json!({ "lens": lens, "params": opt_in })).await;
            assert!(
                with_neighbors["neighbors"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty()),
                "{lens} with neighbor_limit must emit neighbors: {with_neighbors:#}"
            );
            assert_eq!(
                with_neighbors["neighbors_page"]["has_more"], true,
                "{lens} cut neighbors must emit neighbors_page: {with_neighbors:#}"
            );
        }
    }

    #[tokio::test]
    async fn issue_25_follow_trail_neighbor_result_at_and_sibling_count() {
        let base_steps = json!([{ "step": "follow_trail", "kind": "re_export_chain" }]);
        let target = "config::paths::data_dir";

        // Default follow_trail omits `neighbors`: step 0 reports `count_only`
        // and excludes siblings.
        let default_resp = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": base_steps }
        }))
        .await;
        assert!(default_resp.get("neighbors").is_none(), "{default_resp:#}");
        let default_step0 = step_record(&default_resp, 0);
        assert_eq!(default_step0["result"], "neighbors", "{default_step0:#}");
        assert_eq!(
            default_step0["result_at"], "count_only",
            "{default_step0:#}"
        );
        assert_eq!(
            step_record(&default_resp, 1)["result_at"],
            "response",
            "{default_resp:#}"
        );
        let non_sibling_count = default_step0["result_count"]
            .as_u64()
            .expect("step 0 result_count");

        // Opt-in `neighbor_limit` without siblings: step 0 reports `response`
        // and matches the rendered non-sibling count.
        let no_siblings = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": target,
                "steps": base_steps,
                "neighbor_limit": 20
            }
        }))
        .await;
        let rows = no_siblings["neighbors"].as_array().expect("neighbors");
        assert!(
            rows.iter().all(|row| row["relation"] != "sibling"),
            "{no_siblings:#}"
        );
        assert_eq!(step_record(&no_siblings, 0)["result_at"], "response");
        assert_eq!(
            step_record(&no_siblings, 0)["result_count"],
            json!(rows.len())
        );
        assert_eq!(non_sibling_count, rows.len() as u64);

        // Opt-in `include_siblings: true`: includes sibling rows and increases
        // `result_count` to match the eligible total.
        let with_siblings = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": target,
                "steps": base_steps,
                "include_siblings": true
            }
        }))
        .await;
        let sib_rows = with_siblings["neighbors"].as_array().expect("neighbors");
        assert!(
            sib_rows.iter().any(|row| row["relation"] == "sibling"),
            "{with_siblings:#}"
        );
        let sib_total = with_siblings["neighbors_page"]["total"]
            .as_u64()
            .unwrap_or(sib_rows.len() as u64);
        assert_eq!(step_record(&with_siblings, 0)["result_at"], "response");
        assert_eq!(
            step_record(&with_siblings, 0)["result_count"],
            json!(sib_total)
        );
        assert!(
            sib_total > non_sibling_count,
            "{sib_total} <= {non_sibling_count}"
        );

        // `detail: inspect` with explicit `include_siblings: false` overrides
        // the preset and matches `non_sibling_count`.
        let inspect_no_sib = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": target,
                "steps": base_steps,
                "detail": "inspect",
                "include_siblings": false
            }
        }))
        .await;
        assert_eq!(step_record(&inspect_no_sib, 0)["result_at"], "response");
        assert_eq!(
            step_record(&inspect_no_sib, 0)["result_count"],
            json!(non_sibling_count)
        );

        // Surviving final `goto` with default omitted neighbors also reports
        // `count_only` and excludes siblings from `result_count`.
        let final_goto = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "agent::RuntimeAgentConfig",
                "steps": [{ "step": "goto", "qualified_name": target }]
            }
        }))
        .await;
        assert!(final_goto.get("neighbors").is_none(), "{final_goto:#}");
        assert_eq!(step_record(&final_goto, 0)["result_at"], "count_only");
        assert_eq!(step_record(&final_goto, 1)["result_at"], "count_only");
        assert_eq!(
            step_record(&final_goto, 1)["result_count"],
            json!(non_sibling_count)
        );
    }

    #[tokio::test]
    async fn issue_26_follow_trail_dependencies_opt_in_exports_and_bounded_imports() {
        let dep_steps = json!([{ "step": "follow_trail", "kind": "dependencies" }]);
        let target = "agent";

        // Default `follow_trail(dependencies)` on a module omits `exports` and
        // `exports_page`, strips `from_module`, and bounds imports.
        let default_resp = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": dep_steps }
        }))
        .await;
        assert!(default_resp.get("exports").is_none(), "{default_resp:#}");
        assert!(
            default_resp.get("exports_page").is_none(),
            "{default_resp:#}"
        );
        let trail = default_resp["trail"]
            .as_array()
            .expect("dependencies trail");
        assert!(!trail.is_empty(), "{default_resp:#}");
        let mut saw_omitted_imports = false;
        for slot in trail {
            let dep = &slot["dependency"];
            let has_symbols = dep["symbols"].as_array().is_some_and(|s| {
                assert!(s.len() <= 5, "{slot:#}");
                !s.is_empty()
            });
            if has_symbols && dep["import_count"].as_u64().unwrap_or(0) > 0 {
                assert!(dep.get("imports").is_none(), "{slot:#}");
                assert_eq!(dep["imports_page"]["returned"], 0, "{slot:#}");
                assert_eq!(dep["imports_page"]["has_more"], true, "{slot:#}");
                assert_eq!(dep["imports_page"]["order_by"], "visible_name", "{slot:#}");
                saw_omitted_imports = true;
            }
            if let Some(imports) = dep["imports"].as_array() {
                assert!(!has_symbols, "overview must omit raw imports: {slot:#}");
                assert!(imports.len() <= 5, "{slot:#}");
                assert!(
                    imports.iter().all(|b| b.get("from_module").is_none()),
                    "{slot:#}"
                );
            }
        }
        assert!(
            saw_omitted_imports,
            "expected a dependency with symbols and omitted imports: {default_resp:#}"
        );

        // Explicit `exports_limit`, `include_exports: true`, and `inspect`
        // restore `exports`; `inspect` + `include_exports: false` keeps
        // `exports_page`; `exports_limit: 0` omits both; `debug` uncaps.
        let by_limit = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": dep_steps, "exports_limit": 2 }
        }))
        .await;
        assert_eq!(
            by_limit["exports"].as_array().map(Vec::len),
            Some(2),
            "{by_limit:#}"
        );

        let by_flag = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": dep_steps, "include_exports": true }
        }))
        .await;
        assert!(
            by_flag["exports"].as_array().is_some_and(|e| !e.is_empty()),
            "{by_flag:#}"
        );

        let inspect = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": dep_steps, "detail": "inspect" }
        }))
        .await;
        assert!(
            inspect["exports"].as_array().is_some_and(|e| !e.is_empty()),
            "{inspect:#}"
        );

        let inspect_no_exports = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": target,
                "steps": dep_steps,
                "detail": "inspect",
                "include_exports": false
            }
        }))
        .await;
        assert!(
            inspect_no_exports.get("exports").is_none(),
            "{inspect_no_exports:#}"
        );
        assert_eq!(
            inspect_no_exports["exports_page"]["returned"], 0,
            "{inspect_no_exports:#}"
        );
        assert_eq!(
            inspect_no_exports["exports_page"]["has_more"], true,
            "{inspect_no_exports:#}"
        );

        let zero_exports = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": dep_steps, "exports_limit": 0 }
        }))
        .await;
        assert!(zero_exports.get("exports").is_none(), "{zero_exports:#}");
        assert!(
            zero_exports.get("exports_page").is_none(),
            "{zero_exports:#}"
        );

        let dbg = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": dep_steps, "detail": "debug" }
        }))
        .await;
        assert!(
            dbg["exports"].as_array().is_some_and(|e| !e.is_empty()),
            "{dbg:#}"
        );
        for slot in dbg["trail"].as_array().expect("debug trail") {
            let dep = &slot["dependency"];
            assert!(dep.get("symbols_page").is_none(), "{slot:#}");
            assert!(dep.get("imports_page").is_none(), "{slot:#}");
            if let Some(imports) = dep["imports"].as_array() {
                assert!(
                    imports.iter().all(|b| b.get("from_module").is_none()),
                    "{slot:#}"
                );
            }
        }

        // Cursor replay preserves omitted exports by default and explicit
        // `exports_limit` when requested on page 1.
        let page1_omitted = on_point_observe(json!({
            "lens": "follow_trail",
            "params": { "qualified_name": target, "steps": dep_steps, "limit": 1 }
        }))
        .await;
        assert!(page1_omitted.get("exports").is_none(), "{page1_omitted:#}");
        assert_eq!(
            page1_omitted["page"]["has_more"], true,
            "agent must have >= 2 dependency slots for cursor replay: {page1_omitted:#}"
        );
        let page2_omitted = on_point_next_page(&page1_omitted, "follow_trail", json!({})).await;
        assert!(page2_omitted.get("exports").is_none(), "{page2_omitted:#}");
        assert!(
            page2_omitted.get("exports_page").is_none(),
            "{page2_omitted:#}"
        );

        let page1_kept = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": target,
                "steps": dep_steps,
                "limit": 1,
                "exports_limit": 2
            }
        }))
        .await;
        assert_eq!(
            page1_kept["exports"].as_array().map(Vec::len),
            Some(2),
            "{page1_kept:#}"
        );
        assert_eq!(
            page1_kept["page"]["has_more"], true,
            "agent must have >= 2 dependency slots for cursor replay: {page1_kept:#}"
        );
        let page2_kept = on_point_next_page(&page1_kept, "follow_trail", json!({})).await;
        assert_eq!(
            page2_kept["exports"].as_array().map(Vec::len),
            Some(2),
            "{page2_kept:#}"
        );
    }
}
