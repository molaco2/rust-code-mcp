use super::*;
use crate::response::{ListMeta, finalize_read_v2_result};
use serde_json::json;

#[test]
fn status_words_map_onto_three_facts() {
    for (word, facts) in [
        ("ok", (true, true, true)),
        ("incomplete", (true, false, true)),
        ("partial", (true, true, false)),
        ("empty", (false, true, true)),
        ("requires_setup", (false, false, false)),
        ("stale", (false, false, false)),
    ] {
        let status = StatusFacts::of_word(word);
        assert_eq!(
            (status.answered, status.complete, status.exhaustive),
            facts,
            "{word}"
        );
    }
}

#[test]
fn binding_visibility_is_spelled_as_the_source_spells_it() {
    assert_eq!(
        source_visibility("pub(in agent)", "agent::turn"),
        "pub(super)"
    );
    assert_eq!(
        source_visibility("pub(in agent::turn)", "agent::turn"),
        "private"
    );
    assert_eq!(source_visibility("pub(in a)", "a::b::c"), "pub(crate)");
    assert_eq!(
        source_visibility("pub(in a::b)", "a::b::c::d"),
        "pub(in crate::b)"
    );
    assert_eq!(source_visibility("pub", "a::b"), "pub");
    assert_eq!(source_visibility("pub(crate)", "a::b"), "pub(crate)");
}

#[test]
fn wire_page_omits_defaults_and_preserves_non_defaults() {
    // Default list ("candidates"), default offset (0), default limit (50) are omitted.
    let default_meta = ListMeta {
        total_match_count: 1,
        offset: 0,
        limit: 50,
        summary: false,
        returned_match_count: 1,
        has_more: None,
        total_is_lower_bound: None,
        order_by: None,
    };
    let page = serde_json::to_value(WirePage::from_discover_list_meta(
        "candidates",
        &default_meta,
        None,
    ))
    .expect("serialize WirePage");
    assert_eq!(
        page,
        json!({ "returned": 1, "total": 1, "has_more": false })
    );

    // Non-default limit and next_cursor stay; next_offset is derived.
    let paged_meta = ListMeta {
        total_match_count: 3,
        offset: 0,
        limit: 1,
        summary: false,
        returned_match_count: 1,
        has_more: None,
        total_is_lower_bound: None,
        order_by: None,
    };
    let paged = serde_json::to_value(WirePage::from_discover_list_meta(
        "candidates",
        &paged_meta,
        Some("discover-v2.x.y".to_owned()),
    ))
    .expect("serialize WirePage");
    assert_eq!(
        paged,
        json!({
            "limit": 1,
            "returned": 1,
            "total": 3,
            "has_more": true,
            "next_offset": 1,
            "next_cursor": "discover-v2.x.y"
        })
    );

    // Non-default list ("rows") and non-zero offset stay.
    let later_meta = ListMeta {
        total_match_count: 9,
        offset: 3,
        limit: 1,
        summary: false,
        returned_match_count: 1,
        has_more: None,
        total_is_lower_bound: None,
        order_by: None,
    };
    let later = serde_json::to_value(WirePage::from_discover_list_meta("rows", &later_meta, None))
        .expect("serialize WirePage");
    assert_eq!(later["offset"], 3);
    assert_eq!(later["list"], "rows");
    assert_eq!(later["next_offset"], 4);

    // Sub-list page with hint omits default offset 0 and list.
    let hint_page = serde_json::to_value(WirePage::from_cut_window(
        None,
        None,
        0,
        Some(17),
        true,
        Some("neighbor_limit=17 lists all".to_owned()),
        None,
    ))
    .expect("serialize hint WirePage");
    assert_eq!(
        hint_page,
        json!({
            "returned": 0,
            "total": 17,
            "has_more": true,
            "hint": "neighbor_limit=17 lists all"
        })
    );
}

#[test]
fn wire_page_serializes_order_by_when_present() {
    let meta = ListMeta {
        total_match_count: 2,
        offset: 0,
        limit: 50,
        summary: false,
        returned_match_count: 2,
        ..ListMeta::default()
    }
    .with_order_by("qualified_name");
    let page = serde_json::to_value(WirePage::from_discover_list_meta("candidates", &meta, None))
        .expect("serialize WirePage");
    assert_eq!(
        page,
        json!({
            "returned": 2,
            "total": 2,
            "has_more": false,
            "order_by": "qualified_name"
        })
    );

    let cut = serde_json::to_value(
        WirePage::from_cut_list(Some(1), Some(4), true).with_order_by("visible_name"),
    )
    .expect("serialize cut WirePage");
    assert_eq!(cut["order_by"], "visible_name");

    let bare = serde_json::to_value(WirePage::from_cut_list(Some(1), Some(1), false))
        .expect("serialize bare WirePage");
    assert!(bare.get("order_by").is_none(), "{bare:#}");
}

#[test]
fn limit_zero_count_only_probe_never_loops() {
    let meta = ListMeta {
        total_match_count: 14,
        offset: 0,
        limit: 0,
        summary: false,
        returned_match_count: 0,
        has_more: Some(true),
        total_is_lower_bound: None,
        order_by: None,
    };
    let page = serde_json::to_value(WirePage::from_discover_list_meta(
        "candidates",
        &meta,
        Some("stale-cursor-must-drop".to_owned()),
    ))
    .expect("serialize WirePage");
    assert_eq!(page["limit"], 0, "{page:#}");
    assert_eq!(page["returned"], 0, "{page:#}");
    assert_eq!(page["total"], 14, "{page:#}");
    assert_eq!(page["has_more"], false, "{page:#}");
    assert!(page.get("next_offset").is_none(), "{page:#}");
    assert!(page.get("next_cursor").is_none(), "{page:#}");

    let lower_bound = ListMeta {
        total_match_count: 14,
        offset: 0,
        limit: 0,
        summary: false,
        returned_match_count: 0,
        has_more: None,
        total_is_lower_bound: Some(true),
        order_by: None,
    };
    let page = serde_json::to_value(WirePage::from_discover_list_meta(
        "candidates",
        &lower_bound,
        None,
    ))
    .expect("serialize WirePage");
    assert_eq!(page["has_more"], false, "{page:#}");
    assert!(page.get("next_offset").is_none(), "{page:#}");
}

#[test]
fn role_node_omits_empty_fields() {
    let named = serde_json::to_value(RoleNode::named("a::f")).expect("RoleNode");
    assert_eq!(named, json!({ "qualified_name": "a::f" }));

    let with_kind = serde_json::to_value(RoleNode {
        qualified_name: "a::f".to_owned(),
        id: None,
        node_kind: None,
        item_kind: None,
        target_kind: Some("lib".to_owned()),
        target_kinds: None,
    })
    .expect("RoleNode");
    assert_eq!(
        with_kind,
        json!({ "qualified_name": "a::f", "target_kind": "lib" })
    );
}

#[test]
fn snake_names() {
    assert_eq!(snake_name("ExternCrateImport"), "extern_crate_import");
    assert_eq!(snake_name("Item"), "item");
    assert_eq!(snake_name("already_snake"), "already_snake");
}

#[test]
fn the_read_envelope_hoists_its_slots_and_appends_the_extra_diagnostics() {
    let payload = json!({
        "status": {"answered": true, "complete": true, "exhaustive": true},
        "focus": {"scale": "file"},
        "candidates": [{"qualified_name": "a::b"}],
        "diagnostics": [{"kind": "own"}],
        "page": {"returned": 1, "total": 1, "has_more": false},
        "timings": {"total_ms": 3},
        "token_cost": 9,
    });
    let envelope = read_envelope(payload, vec![json!({"kind": "extra"})]);
    assert_eq!(
        envelope,
        json!({
            "v": ENVELOPE_V,
            "status": {"answered": true, "complete": true, "exhaustive": true},
            "focus": {"scale": "file"},
            "data": {"candidates": [{"qualified_name": "a::b"}], "token_cost": 9},
            "diagnostics": [{"kind": "own"}, {"kind": "extra"}],
            "page": {"returned": 1, "total": 1, "has_more": false},
            "timings": {"total_ms": 3},
        })
    );
    // With no status, no diagnostics and no page: the facts of `ok`, and nothing empty is sent.
    let bare = read_envelope(json!({"rows": []}), Vec::new());
    assert_eq!(
        bare,
        json!({
            "v": ENVELOPE_V,
            "status": StatusFacts::of_word("ok").to_value(),
            "data": {"rows": []},
        })
    );
}

#[test]
fn null_members_go_and_null_array_elements_stay() {
    let mut value = json!({"a": null, "b": {"c": null, "d": [null, {"e": null}]}, "f": []});
    drop_null_members(&mut value);
    assert_eq!(value, json!({"b": {"d": [null, {}]}, "f": []}));
}

#[test]
fn finalize_read_v2_token_cost_parity_test() {
    // 1. JSON-only payload (e.g. `discover` lookup miss with workspace already populated).
    let discover_payload = json!({
        "status": {"answered": false, "complete": true, "exhaustive": true},
        "candidates": [],
        "diagnostics": [{
            "kind": "lookup_miss",
            "message": "no exact match",
            "next_step": {
                "tool": "discover",
                "arguments": {
                    "workspace": "/workspace/example",
                    "request": {"mode": "lookup", "params": {"name": "foo", "fuzzy": true}}
                }
            }
        }],
        "page": {"returned": 0, "total": 0, "has_more": false},
        "token_cost": 0
    });
    let result = finalize_read_v2_result(discover_payload, Vec::new(), None).expect("finalize");
    assert_eq!(result.content.len(), 1);
    let sent_text = result.content[0].as_text().expect("text").text.as_str();
    let env: Value = serde_json::from_str(sent_text).expect("valid json");
    assert_eq!(env["v"], ENVELOPE_V);
    assert_eq!(
        env["data"]["token_cost"].as_u64().expect("token_cost") as usize,
        sent_text.len().div_ceil(4)
    );

    // 2. Multi-block payload (`observe` `show_body` with extracted source text block).
    let observe_payload = json!({
        "status": {"answered": true, "complete": true, "exhaustive": true},
        "body": {
            "file": "src/lib.rs",
            "line_start": 1,
            "line_end": 3,
            "text": "pub fn alpha() -> usize {\n    42\n}\n"
        },
        "token_cost": 0
    });
    let result = finalize_read_v2_result(observe_payload.clone(), Vec::new(), None).expect("body");
    assert_eq!(result.content.len(), 2, "envelope JSON + source text block");
    let total_bytes: usize = result
        .content
        .iter()
        .map(|block| block.as_text().expect("text").text.len())
        .sum();
    let env: Value = serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap();
    let cost = env["data"]["token_cost"].as_u64().expect("token_cost") as usize;
    assert_eq!(cost, total_bytes.div_ceil(4));

    // 3. Budget refusal uses the exact converged wire `token_cost`.
    let err = finalize_read_v2_result(observe_payload, Vec::new(), Some(cost - 1))
        .expect_err("budget exceeded");
    let err_data = err.data.as_ref().expect("error data");
    assert_eq!(err_data["kind"], "view_too_large");
    assert_eq!(err_data["field"], "request.params.budget");
    assert_eq!(err_data["value"], cost - 1);
}
