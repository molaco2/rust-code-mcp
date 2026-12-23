use super::*;

#[test]
fn a_cursor_round_trips_and_a_damaged_one_is_refused() {
    let cursor = DiscoverCursor {
        graph: "abc".to_owned(),
        request: request_key("lookup x"),
        offset: 50,
        limit: 50,
    };
    let text = encode(&cursor);
    assert!(text.starts_with("discover-v2."), "{text}");
    assert_eq!(decode(&text).expect("decodes"), cursor);
    let damaged = text.replacen("discover-v2.", "discover-v2.A", 1);
    let error = decode(&damaged).expect_err("damaged");
    assert_eq!(
        error
            .data
            .as_ref()
            .and_then(|data| data.get("kind"))
            .cloned(),
        Some(serde_json::json!("cursor_invalid"))
    );
}

#[test]
fn an_observe_cursor_names_the_lens_that_made_it() {
    let error = decode("show-body-v2.e30.0123456789abcdef").expect_err("observe cursor");
    let data = error.data.expect("data");
    assert_eq!(data["kind"], "cursor_wrong_lens");
    assert!(error.message.contains("show_body"), "{}", error.message);
}

#[test]
fn the_request_key_tells_requests_apart() {
    assert_eq!(request_key("a"), request_key("a"));
    assert_ne!(request_key("a"), request_key("b"));
}

/// On-point slice 6b: the checksum and the request key are SHA-256, so their values are fixed
/// across Rust releases: the first 16 hex digits of the SHA-256 of the parts joined by a zero
/// byte (`sha256("abc")` is the standard test vector).
#[test]
fn the_cursor_hashes_are_sha256_and_stable() {
    assert_eq!(
        request_key("lookup x"),
        sha256_hex16(&["discover-request", "lookup x"])
    );
    let full = rmc_graph_model::NodeId::from_components(&["discover-request", "lookup x"]).to_hex();
    assert_eq!(full.len(), 64);
    assert_eq!(request_key("lookup x"), full[..16]);
    assert_eq!(
        sha256_hex16(&["abc"]),
        "ba7816bf8f01cfea",
        "sha256(\"abc\")"
    );
}

#[test]
fn a_cursor_of_an_earlier_server_is_stale() {
    let error = decode("discover-v1.e30.0123456789abcdef").expect_err("older cursor");
    let data = error.data.expect("data");
    assert_eq!(data["kind"], "cursor_stale", "{data:#}");
}

#[test]
fn lazy_cursor_fix_builder_runs_only_on_stale_cursor_error() {
    let raw_request = serde_json::json!({
        "workspace": "/abs/ws",
        "cursor": "discover-v1.e30.0123456789abcdef",
        "limit": 10,
        "offset": 5,
        "request": {
            "mode": "lookup",
            "params": { "name": "my_crate::item" }
        }
    });

    // Valid v2 cursor must never invoke the fix builder.
    let valid = encode(&DiscoverCursor {
        graph: "g1".to_owned(),
        request: request_key("lookup my_crate::item"),
        offset: 5,
        limit: 10,
    });
    let mut called = 0usize;
    let decoded = decode_with_lazy_fix(&valid, || {
        called += 1;
        discover_error_fix_from_request(&raw_request)
    })
    .expect("valid v2 cursor decodes");
    assert_eq!(decoded.offset, 5);
    assert_eq!(called, 0, "valid cursor must not run repair builder");

    // Malformed and wrong-lens cursors must never invoke the fix builder either.
    for bad in [
        "not-a-cursor",
        "show-body-v2.e30.0123456789abcdef",
        "discover-v2.e30.0000000000000000",
    ] {
        let mut bad_called = 0usize;
        let _ = decode_with_lazy_fix(bad, || {
            bad_called += 1;
            discover_error_fix_from_request(&raw_request)
        })
        .expect_err("non-stale cursor error");
        assert_eq!(
            bad_called, 0,
            "cursor `{bad}` must not run stale-cursor repair builder"
        );
    }

    // Stale v1 cursor invokes the builder exactly once and attaches the validated replay fix.
    let mut stale_called = 0usize;
    let err = decode_with_lazy_fix("discover-v1.e30.0123456789abcdef", || {
        stale_called += 1;
        discover_error_fix_from_request(&raw_request)
    })
    .expect_err("v1 cursor is stale");
    assert_eq!(stale_called, 1, "stale cursor must invoke builder once");
    let data = err.data.expect("stale cursor error data");
    assert_eq!(data["kind"], "cursor_stale", "{data:#}");
    assert_eq!(data["fix"]["tool"], "discover", "{data:#}");
    assert!(data["fix"]["arguments"].get("cursor").is_none(), "{data:#}");
    assert!(data["fix"]["arguments"].get("offset").is_none(), "{data:#}");
    assert!(data["fix"]["arguments"].get("limit").is_none(), "{data:#}");
    assert_eq!(data["fix"]["arguments"]["workspace"], "/abs/ws", "{data:#}");
}

#[test]
fn paging_equal_to_the_cursor_is_accepted_and_other_paging_is_a_conflict() {
    // 2026-12-14 (v7 runs): agents resend the page size they asked for with every next page.
    let cursor = DiscoverCursor {
        graph: "abc".to_owned(),
        request: request_key("similar_to x"),
        offset: 50,
        limit: 50,
    };
    assert!(check_paging(&cursor, None, None).is_ok());
    assert!(check_paging(&cursor, None, Some(50)).is_ok());
    assert!(check_paging(&cursor, Some(50), Some(50)).is_ok());

    let limit = check_paging(&cursor, None, Some(20)).expect_err("another limit");
    let data = limit.data.expect("error data");
    assert_eq!(data["kind"], "cursor_conflict", "{data}");
    assert_eq!(data["field"], "limit", "{data}");
    assert!(
        limit.message.contains("keeps limit 50") && limit.message.contains("sent limit 20"),
        "{}",
        limit.message
    );

    let offset = check_paging(&cursor, Some(0), None).expect_err("another offset");
    assert_eq!(offset.data.expect("error data")["field"], "offset");
}
