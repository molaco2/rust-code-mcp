use super::test_support::*;
use super::*;
use crate::params::ReadViewDetailParam;

#[tokio::test]
async fn default_observe_responses_leak_no_raw_ids_across_lenses() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    // Representative lenses: item goto (focus + focal_node + neighbors +
    // map-pane scope pins), module zoom-in, show_body (Body-focus `item`
    // id), show_callers (call slice).
    let lenses: Vec<(&str, ObserveRequest)> = vec![
        (
            "goto",
            ObserveRequest::Goto(GotoParams {
                target: callee_target(),
                budget: None,
                allow_stale_snapshot: None,
                exports_consumer: None,
                exports_kind: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        ),
        (
            "zoom",
            ObserveRequest::Zoom(ZoomParams {
                direction: ZoomDirectionParam::In,
                target: NavigationTargetParams {
                    qualified_name: Some("fixture::salience".to_string()),
                    file: None,
                    byte_start: None,
                    byte_end: None,
                    line_start: None,
                    line_end: None,
                    node_id: None,
                },
                budget: None,
                allow_stale_snapshot: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        ),
        (
            "show_body",
            ObserveRequest::ShowBody(ShowBodyParams {
                target: callee_target(),
                budget: None,
                allow_stale_snapshot: None,
                cursor: None,
                line_offset: None,
                line_limit: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        ),
        (
            "show_callers",
            ObserveRequest::ShowCallers(ShowCallersParams {
                target: callee_target(),
                depth: Some(1),
                budget: None,
                allow_stale_snapshot: None,
                cursor: None,
                list: None,
                offset: None,
                limit: None,
                caller_target_kinds: None,
                callee_target_kinds: None,
                caller_crate: None,
                include_references: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        ),
    ];

    for (lens, request) in lenses {
        let json = observe_json(
            ObserveParams {
                workspace: dir.clone(),
                request,
            },
            &runtime,
        )
        .await;

        let mut leaks = Vec::new();
        collect_raw_id_leaks(&json, "$", &mut leaks);
        assert!(leaks.is_empty(), "{lens} leaked raw ids: {leaks:?}\n{json}");

        // Hidden ids drop the fields entirely rather than nulling them.
        assert!(json["focus"].get("id").is_none(), "{lens}: {json}");
        assert!(
            json["map_pane"].get("current_path").is_none(),
            "{lens}: {json}"
        );

        // PR-6: overview (the omitted-detail default) never carries the
        // map-pane reuse key, and the pane itself is opt-in. Output-9 step 7: a pane that the
        // request did not ask for is not sent at all.
        assert!(json.get("map_pane").is_none(), "{lens}: {json}");

        // Name-based navigation stays fully usable.
        // On-point slice 6b (changed on purpose): `display_name` is sent only when it is not
        // the last segment of `qualified_name`.
        if let Some(focal) = json.get("focal_node") {
            assert!(focal["qualified_name"].is_string(), "{lens}: {json}");
            assert!(focal.get("id").is_none(), "{lens}: {json}");
        }
    }
}

#[tokio::test]
async fn default_map_pane_opt_in_renders_scope_and_key_without_ids() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    // Explicit include_map_pane at the omitted-detail default: the scope pins come back with
    // the reuse key (on-point slice 1, defect `10 I-5`: PR-6.5 hid the key without a preset, so
    // the reuse loop needed one), and every pin still passes the hidden-id chokepoint.
    let mut json = observe_json(
        goto_callee_with(
            ReadViewOptionsParams {
                include_map_pane: Some(true),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;

    let key = json["map_pane"]["key"]
        .as_str()
        .unwrap_or_else(|| panic!("an included pane carries its key: {json}"));
    assert_eq!(key.len(), 64, "{json}");
    assert!(json["map_pane"].get("omitted").is_none(), "{json}");
    // The pane says which target kinds it lists (default lib, bin; no spurious unknown).
    assert_eq!(
        json["map_pane"]["scope"]["target_kinds"],
        serde_json::json!(["lib", "bin"]),
        "{json}"
    );
    // The key is a scope digest, not a node id: the id check reads the rest.
    if let Some(pane) = json["map_pane"].as_object_mut() {
        pane.remove("key");
    }
    let scope = json["map_pane"].get("scope").expect("opted-in scope");
    for crate_pin in scope["crates"].as_array().into_iter().flatten() {
        assert!(crate_pin["qualified_name"].is_string(), "{json}");
        assert!(crate_pin.get("id").is_none(), "{json}");
    }
    for module_pin in scope["modules"].as_array().into_iter().flatten() {
        assert!(module_pin["qualified_name"].is_string(), "{json}");
        assert!(module_pin.get("id").is_none(), "{json}");
    }
    let mut leaks = Vec::new();
    collect_raw_id_leaks(&json, "$", &mut leaks);
    assert!(
        leaks.is_empty(),
        "opted-in map pane leaked raw ids: {leaks:?}\n{json}"
    );
}

#[tokio::test]
async fn inspect_and_debug_details_render_the_map_pane_key() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    for detail in [ReadViewDetailParam::Compact, ReadViewDetailParam::Full] {
        let json = observe_json(
            goto_callee_with(
                ReadViewOptionsParams {
                    detail: Some(detail),
                    ..Default::default()
                },
                &dir,
            ),
            &runtime,
        )
        .await;

        let key = json["map_pane"]["key"]
            .as_str()
            .unwrap_or_else(|| panic!("{detail:?} must emit the reuse key: {json}"));
        assert_eq!(key.len(), 64, "{detail:?}: {json}");
        assert!(json["map_pane"]["scope"].is_object(), "{detail:?}: {json}");
    }
}

#[tokio::test]
async fn explicit_map_pane_opt_out_suppresses_all_content() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    let cases = [
        (
            "inspect",
            ReadViewOptionsParams {
                detail: Some(ReadViewDetailParam::Compact),
                ids: Some(crate::params::ReadViewIdStyleParam::Short),
                include_map_pane: Some(false),
                ..Default::default()
            },
        ),
        (
            "debug-preset",
            ReadViewOptionsParams {
                detail: Some(ReadViewDetailParam::Full),
                ids: Some(crate::params::ReadViewIdStyleParam::Full),
                include_map_pane: Some(false),
                ..Default::default()
            },
        ),
        (
            "debug",
            ReadViewOptionsParams {
                debug: Some(true),
                include_map_pane: Some(false),
                ..Default::default()
            },
        ),
    ];

    for (case, view_options) in cases {
        let json = observe_json(goto_callee_with(view_options, &dir), &runtime).await;
        // Output-9 step 7: an opted-out pane is not sent, so it carries no key, path, or scope.
        assert!(json.get("map_pane").is_none(), "{case}: {json}");
    }
}

#[tokio::test]
async fn observe_ids_full_restores_raw_node_ids() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    // include_map_pane opts the scope back in (the PR-6 default omits it)
    // so the map-pane pin ids stay covered.
    let json = observe_json(
        goto_callee_with(
            ReadViewOptionsParams {
                ids: Some(crate::params::ReadViewIdStyleParam::Full),
                include_map_pane: Some(true),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;

    let callee_hex = synthetic_node_id(5).to_hex();
    assert_eq!(
        json["focus"]["id"].as_str(),
        Some(callee_hex.as_str()),
        "{json}"
    );
    assert_eq!(
        json["focal_node"]["id"].as_str(),
        Some(callee_hex.as_str()),
        "{json}"
    );
    let current_path = json["map_pane"]["current_path"]
        .as_array()
        .expect("current_path present under full ids");
    assert!(!current_path.is_empty(), "{json}");
    assert!(
        current_path
            .iter()
            .all(|id| id.as_str().is_some_and(|id| id.len() == 64)),
        "{json}"
    );
    let scope_crates = json["map_pane"]["scope"]["crates"]
        .as_array()
        .expect("map-pane crates under full ids");
    assert!(
        scope_crates
            .iter()
            .all(|pin| pin["id"].as_str().is_some_and(|id| id.len() == 64)),
        "{json}"
    );
}

#[tokio::test]
async fn observe_ids_short_renders_display_prefixes() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    let json = observe_json(
        goto_callee_with(
            ReadViewOptionsParams {
                ids: Some(crate::params::ReadViewIdStyleParam::Short),
                include_map_pane: Some(true),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;

    let callee_prefix = &synthetic_node_id(5).to_hex()[..8];
    assert_eq!(json["focus"]["id"].as_str(), Some(callee_prefix), "{json}");
    assert_eq!(
        json["focal_node"]["id"].as_str(),
        Some(callee_prefix),
        "{json}"
    );
    let current_path = json["map_pane"]["current_path"]
        .as_array()
        .expect("current_path present under short ids");
    assert!(
        current_path
            .iter()
            .all(|id| id.as_str().is_some_and(|id| id.len() == 8)),
        "{json}"
    );
}

#[tokio::test]
async fn observe_debug_forces_full_ids_over_default_hidden() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    let json = observe_json(
        goto_callee_with(
            ReadViewOptionsParams {
                debug: Some(true),
                include_map_pane: Some(true),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;

    let callee_hex = synthetic_node_id(5).to_hex();
    assert_eq!(
        json["focal_node"]["id"].as_str(),
        Some(callee_hex.as_str()),
        "{json}"
    );
    assert!(json["map_pane"]["current_path"].is_array(), "{json}");
}

/// End-to-end test of the call-slice cap (`rmc-tools-observe-render/src/observe_render_context.rs`)
/// on the on-point fixture (slice 0c part 2 of `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use crate::observe::test_support::on_point_observe;
    use serde_json::json;

    #[tokio::test]
    async fn defect_12_i_11_a_capped_call_list_gives_a_cursor_or_a_hint() {
        // TranscriptRecord has 11 reference rows; the fixture has no list above the hidden cap of
        // 12, so `callsite_limit` caps it at 3, on the same unpaged path.
        let response = on_point_observe(json!({
            "lens": "show_callers",
            "params": {
                "qualified_name": "store::record::TranscriptRecord",
                "include_references": true,
                "callsite_limit": 3,
            }
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        if response["callgraph"]["callers_truncated"]["truncated"] == true {
            let cursor = response.pointer("/pagination/page/next_cursor").is_some();
            let step = response.to_string().contains("next_step");
            assert!(cursor || step, "a cursor or a next step: {response:#}");
        }
    }
}
