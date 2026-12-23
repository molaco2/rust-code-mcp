use super::*;

fn case(mode: &str, params: &str) -> DiscoverRequest {
    serde_json::from_str(&format!(r#"{{"mode":"{mode}","params":{params}}}"#))
        .expect("valid discover request")
}

#[test]
fn issue_41_discover_default_limits_and_explicit_opt_in() {
    let cases = [
        ("workspace_overview", "{}", 50),
        ("lookup", r#"{"name":"a::b"}"#, 50),
        ("by_content", r#"{"kind":"text","query":"q"}"#, 20),
        ("by_content", r#"{"kind":"semantic","query":"q"}"#, 20),
        ("by_content", r#"{"kind":"exact_literal","query":"q"}"#, 20),
        ("by_content", r#"{"kind":"hybrid","query":"q"}"#, 15),
        ("similar_to", r#"{"anchor":{"qualified_name":"a::b"}}"#, 20),
        ("cluster", r#"{"substrate":"functions"}"#, 15),
        ("by_signature", r#"{"scope":{}}"#, 20),
        ("by_attribute", r#"{"pattern":"D","scope":{}}"#, 20),
        ("structural", r#"{"role":"unsafe"}"#, 15),
        ("list_contents", r#"{"target":{"qualified_name":"a"}}"#, 20),
        ("structural_summary", r#"{"role":"name_collisions"}"#, 12),
    ];
    let default_pg = ListPaginationParams::default();
    let opt_in = ListPaginationParams {
        limit: Some(150),
        offset: Some(10),
        summary: Some(true),
        ..ListPaginationParams::default()
    };
    for (mode, params, expected) in cases {
        let req = case(mode, params);
        assert_eq!(default_discover_limit(&req), expected, "{mode}:{params}");
        assert_eq!(discover_page(&req, &default_pg).limit, expected);
        let page = discover_page(&req, &opt_in);
        assert_eq!((page.limit, page.offset, page.summary), (150, 10, true));
    }
}

#[test]
fn vector_modes_clamp_a_page_above_their_maximum() {
    // 2026-12-14 (v7 run p7-v7-11-T): `cluster` with `limit: 20000` gave 13–15 MB pages.
    let big = ListPaginationParams {
        limit: Some(20_000),
        ..ListPaginationParams::default()
    };
    for (mode, params) in [
        ("cluster", r#"{"substrate":"items","threshold":0.82}"#),
        ("similar_to", r#"{"anchor":{"qualified_name":"a::b"}}"#),
    ] {
        let req = case(mode, params);
        assert_eq!(discover_max_limit(&req), Some(DISCOVER_VECTOR_MAX_LIMIT));
        let (page, clamped) = discover_page_clamped(&req, &big);
        assert_eq!(page.limit, DISCOVER_VECTOR_MAX_LIMIT, "{mode}");
        assert_eq!(clamped, Some((20_000, DISCOVER_VECTOR_MAX_LIMIT)), "{mode}");
        let at_max = ListPaginationParams {
            limit: Some(DISCOVER_VECTOR_MAX_LIMIT),
            ..ListPaginationParams::default()
        };
        assert_eq!(discover_page_clamped(&req, &at_max).1, None, "{mode}");
    }
    let list = case("list_contents", r#"{"target":{"qualified_name":"a"}}"#);
    assert_eq!(discover_max_limit(&list), None);
    let (page, clamped) = discover_page_clamped(&list, &big);
    assert_eq!((page.limit, clamped), (20_000, None));
}
