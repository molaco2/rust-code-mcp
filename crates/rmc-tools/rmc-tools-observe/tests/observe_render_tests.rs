use super::test_support::*;
use super::*;
use crate::params::{ReadViewDetailParam, ShowCallersParams};

#[tokio::test]
async fn default_observe_module_focus_caps_exports_with_truncation_metadata() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    // Omitted detail (Overview): exports stay present on a module focus
    // but are capped at 25 of the fixture's 30, with the explicit
    // {returned, total, truncated} metadata and the alphabetical head.
    let json = observe_json(
        goto_salience_module_with(ReadViewOptionsParams::default(), &dir),
        &runtime,
    )
    .await;
    let exports = json["exports"].as_array().expect("capped exports");
    assert_eq!(exports.len(), 25, "{json}");
    assert_eq!(exports[0]["visible_name"], "export_00", "{json}");
    assert_eq!(exports[24]["visible_name"], "export_24", "{json}");
    assert_eq!(json["exports_page"]["returned"], 25, "{json}");
    assert_eq!(
        json["exports_page"]["total"], FIXTURE_EXPORT_COUNT,
        "{json}"
    );
    assert_eq!(json["exports_page"]["has_more"], true, "{json}");

    // An explicit exports_limit overrides the Overview default.
    let json = observe_json(
        goto_salience_module_with(
            ReadViewOptionsParams {
                exports_limit: Some(5),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;
    assert_eq!(
        json["exports"].as_array().expect("exports").len(),
        5,
        "{json}"
    );
    assert_eq!(json["exports_page"]["returned"], 5, "{json}");

    // Explicit detail: debug keeps the uncapped payload — every export,
    // with no cut-list page block.
    let json = observe_json(
        goto_salience_module_with(
            ReadViewOptionsParams {
                detail: Some(ReadViewDetailParam::Full),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;
    assert_eq!(
        json["exports"].as_array().expect("full exports").len(),
        FIXTURE_EXPORT_COUNT,
        "{json}"
    );
    assert!(json.get("exports_page").is_none(), "{json}");

    // detail: inspect (cap 50) also returns all 30 complete.
    let json = observe_json(
        goto_salience_module_with(
            ReadViewOptionsParams {
                detail: Some(ReadViewDetailParam::Compact),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;
    assert_eq!(
        json["exports"].as_array().expect("inspect exports").len(),
        FIXTURE_EXPORT_COUNT,
        "{json}"
    );
    assert!(json.get("exports_page").is_none(), "{json}");

    // Explicit omission omits `exports` and still reports the omitted
    // list against the actual number of available exports in `exports_page`.
    let json = observe_json(
        goto_salience_module_with(
            ReadViewOptionsParams {
                include_exports: Some(false),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;
    assert!(json.get("exports").is_none(), "{json}");
    assert_eq!(json["exports_page"]["returned"], 0, "{json}");
    assert_eq!(
        json["exports_page"]["total"], FIXTURE_EXPORT_COUNT,
        "{json}"
    );
    assert_eq!(json["exports_page"]["has_more"], true, "{json}");
}

#[tokio::test]
async fn observe_lists_emit_explicit_completeness_metadata() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    // Neighbor cap below the fixture's neighbor count at the default
    // detail level: native v2 `neighbors_page`.
    let json = observe_json(
        goto_callee_with(
            ReadViewOptionsParams {
                neighbor_limit: Some(1),
                include_siblings: Some(true),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;
    let neighbors = json["neighbors"].as_array().expect("neighbors");
    let mut kinds = std::collections::BTreeSet::new();
    for neighbor in neighbors {
        let key = (
            neighbor["relation"].to_string(),
            neighbor["relation"] == "child" && neighbor["loc"]["scale"] == "module",
        );
        assert!(kinds.insert(key), "one row of each kind: {json}");
    }
    assert_eq!(
        json["neighbors_page"]["returned"],
        neighbors.len(),
        "{json}"
    );
    assert!(
        json["neighbors_page"]["total"]
            .as_u64()
            .is_some_and(|total| total > neighbors.len() as u64),
        "{json}"
    );
    assert_eq!(json["neighbors_page"]["has_more"], true, "{json}");

    // Uncapped neighbors and trail omit cut-list page blocks.
    let json = observe_json(
        goto_callee_with(
            ReadViewOptionsParams {
                detail: Some(ReadViewDetailParam::Full),
                ..Default::default()
            },
            &dir,
        ),
        &runtime,
    )
    .await;
    for (list, metadata) in [("neighbors", "neighbors_page"), ("trail", "trail_page")] {
        assert!(
            json[list].is_array() || (list == "trail" && json.get(list).is_none()),
            "{list}: {json}"
        );
        assert!(json.get(metadata).is_none(), "{metadata}: {json}");
    }

    // Callsite cap on show_callers: the callgraph slice carries `callers_page`.
    let json = observe_json(
        ObserveParams {
            workspace: dir,
            request: ObserveRequest::ShowCallers(ShowCallersParams {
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
                view_options: ReadViewOptionsParams {
                    callsite_limit: Some(0),
                    ..Default::default()
                },
            }),
        },
        &runtime,
    )
    .await;
    let callgraph = &json["callgraph"];
    assert_eq!(
        callgraph["callers"].as_array().expect("callers").len(),
        0,
        "{json}"
    );
    assert_eq!(callgraph["callers_page"]["returned"], 0, "{json}");
    assert_eq!(callgraph["callers_page"]["total"], 1, "{json}");
    assert_eq!(callgraph["callers_page"]["has_more"], true, "{json}");

    // Uncapped call lists explicitly report completeness in `callers_page`/`callees_page`.
    let json = observe_json(
        ObserveParams {
            workspace: temp.path().display().to_string(),
            request: ObserveRequest::ShowCallers(ShowCallersParams {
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
                view_options: ReadViewOptionsParams {
                    detail: Some(ReadViewDetailParam::Full),
                    ..Default::default()
                },
            }),
        },
        &runtime,
    )
    .await;
    let callgraph = &json["callgraph"];
    for (list, page_key) in [("callers", "callers_page"), ("callees", "callees_page")] {
        let returned = callgraph[list]
            .as_array()
            .expect("rendered call list")
            .len();
        assert_eq!(
            callgraph[page_key]["returned"], returned,
            "{page_key}: {json}"
        );
        assert_eq!(callgraph[page_key]["total"], returned, "{page_key}: {json}");
        assert_eq!(callgraph[page_key]["has_more"], false, "{page_key}: {json}");
    }
}

/// Output-9 step 7: an item or body focus sends no `exports` and no unasked `map_pane`, the focal
/// node gives its visibility in the Rust source form, a neighbor gives no `loc` that only repeats
/// its `item_kind`, and a body view gives its byte range once, in `body`.
#[tokio::test]
async fn observe_sends_no_stubs_and_one_body_range() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let dir = temp.path().display().to_string();

    let goto = observe_json(
        goto_callee_with(ReadViewOptionsParams::default(), &dir),
        &runtime,
    )
    .await;
    assert!(goto.get("exports").is_none(), "{goto}");
    assert!(goto.get("map_pane").is_none(), "{goto}");
    if let Some(visibility) = goto["focal_node"]["visibility"].as_str() {
        assert!(
            matches!(visibility, "pub" | "pub(crate)" | "private")
                || visibility.starts_with("pub("),
            "{goto}"
        );
    }
    for neighbor in goto["neighbors"].as_array().expect("neighbors") {
        if neighbor.get("item_kind").is_some() {
            assert!(
                neighbor.get("loc").is_none_or(|loc| loc["kind"] != "item"),
                "{neighbor}"
            );
        }
    }

    let body = observe_json(
        ObserveParams {
            workspace: dir.clone(),
            request: ObserveRequest::ShowBody(crate::params::ShowBodyParams {
                target: callee_target(),
                budget: None,
                allow_stale_snapshot: None,
                cursor: None,
                line_offset: None,
                line_limit: None,
                view_options: ReadViewOptionsParams::default(),
            }),
        },
        &runtime,
    )
    .await;
    // On-point slice 6c (changed on purpose, "byte spans only on node rows"): the body block is
    // no node row; it gives its file and lines, and no byte span, once its lines are known.
    assert!(body["body"]["line_start"].is_u64(), "{body}");
    assert!(body["body"].get("byte_start").is_none(), "{body}");
    assert_eq!(body["focus"]["scale"], "body", "{body}");
    assert!(body["focus"].get("byte_start").is_none(), "{body}");
    assert!(body["focal_node"].get("byte_start").is_none(), "{body}");
    assert!(body.get("exports").is_none(), "{body}");
}

/// End-to-end tests of the `detail` presets (`rmc-tools-observe-render/src/observe_render.rs`)
/// on the on-point fixture (slice 0c part 2 of `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use crate::observe::test_support::on_point_observe;
    use serde_json::json;

    fn len(value: &serde_json::Value) -> usize {
        value.as_array().map_or(0, Vec::len)
    }

    #[tokio::test]
    async fn positive_a_default_module_focus_has_neighbours_and_exports() {
        let response = on_point_observe(json!({
            "lens": "goto", "params": { "qualified_name": "agent::profile" }
        }))
        .await;
        assert!(len(&response["neighbors"]) > 0, "{response:#}");
        assert!(len(&response["exports"]) > 0, "{response:#}");
    }

    #[tokio::test]
    async fn defect_10_i_1_overview_keeps_neighbours_and_exports() {
        let response = on_point_observe(json!({
            "lens": "goto", "params": { "qualified_name": "agent::profile", "detail": "overview" }
        }))
        .await;
        assert!(len(&response["neighbors"]) > 0, "neighbours: {response:#}");
        assert!(len(&response["exports"]) > 0, "exports: {response:#}");
    }

    #[tokio::test]
    async fn defect_12_i_8_overview_keeps_the_caller_rows() {
        let response = on_point_observe(json!({
            "lens": "show_callers",
            "params": { "qualified_name": "config::paths::data_dir", "detail": "overview" }
        }))
        .await;
        assert!(len(&response["callgraph"]["callers"]) > 0, "{response:#}");
    }

    #[tokio::test]
    async fn defect_13_i_4_an_unpaged_trail_past_its_cap_gives_a_cursor_or_a_hint() {
        let response = on_point_observe(json!({
            "lens": "follow_trail",
            "params": {
                "qualified_name": "store::record::TranscriptRecord",
                "steps": [{ "step": "follow_trail", "kind": "references" }],
            }
        }))
        .await;
        // 23 references; today the unpaged trail stops at 10 and says `truncated`.
        assert!(response["error"].is_null(), "{response:#}");
        if response["trail_truncated"]["truncated"] == true {
            let cursor = response.pointer("/pagination/page/next_cursor").is_some();
            let step = response.to_string().contains("next_step");
            assert!(cursor || step, "a cursor or a next step: {response:#}");
        }
    }
}
