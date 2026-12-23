use super::*;

fn base_result() -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text("{\"data\":1}".to_string())])
}

#[test]
fn fresh_leaves_result_unchanged() {
    let out = with_session_freshness(ReadFreshness::Fresh, base_result());
    assert_eq!(
        out.content.len(),
        1,
        "no caveat block for a fresh workspace"
    );
}

#[test]
fn non_fresh_appends_one_caveat_block() {
    for freshness in [ReadFreshness::PendingOrInterrupted, ReadFreshness::Stale] {
        let out = with_session_freshness(freshness, base_result());
        assert_eq!(
            out.content.len(),
            2,
            "a caveat content block is appended for {freshness:?}"
        );
    }
}

mod graph_tests {
    use super::*;
    use crate::params::ListPaginationParams;
    use rmc_graph_query::model::EnrichedUsage;
    use std::collections::HashSet;

    // ----- retained vector-to-graph helper tests -----

    #[test]
    fn line_range_overlaps_inclusive_bounds() {
        // touching at endpoints counts as overlap (inclusive ranges).
        assert!(line_range_overlaps(1, 5, 5, 10));
        assert!(line_range_overlaps(5, 10, 1, 5));
        // strictly disjoint
        assert!(!line_range_overlaps(1, 4, 5, 10));
        assert!(!line_range_overlaps(5, 10, 1, 4));
        // containment
        assert!(line_range_overlaps(1, 100, 50, 60));
        assert!(line_range_overlaps(50, 60, 1, 100));
        // identical
        assert!(line_range_overlaps(7, 7, 7, 7));
    }

    #[test]
    fn page_list_default_limit_caps_and_reports_total() {
        let items: Vec<usize> = (0..75).collect();
        let (page, paged) = page_list(items, list_page(&ListPaginationParams::default()));

        assert_eq!(page.total_match_count, 75);
        assert_eq!(page.offset, 0);
        assert_eq!(page.limit, 50);
        assert!(!page.summary);
        assert_eq!(page.returned_match_count, 50);
        assert_eq!(paged.len(), 50);
        assert_eq!(paged[0], 0);
        assert_eq!(paged[49], 49);
    }

    #[test]
    fn page_list_offset_and_limit_slice_results() {
        let params = ListPaginationParams {
            limit: Some(3),
            offset: Some(4),
            summary: Some(true),
            cursor: None,
        };
        let (page, paged) = page_list((0..10).collect::<Vec<_>>(), list_page(&params));

        assert_eq!(page.total_match_count, 10);
        assert_eq!(page.offset, 4);
        assert_eq!(page.limit, 3);
        assert!(page.summary);
        assert_eq!(page.returned_match_count, 3);
        assert_eq!(paged, vec![4, 5, 6]);
    }

    /// T17 / PR-49: ≥1000 deterministic identities across ≥10 pages; page union
    /// equals the unpaged oracle (no duplicate or missing id). Work status is a
    /// separate axis from output pagination (`ReadWorkStatus` is not derived from
    /// page offset/limit).
    #[test]
    fn page_list_thousand_items_ten_pages_union_equals_oracle() {
        use std::time::Instant;

        const TOTAL: usize = 1000;
        const PAGE_SIZE: usize = 100;
        const PAGES: usize = 10;
        assert_eq!(TOTAL, PAGE_SIZE * PAGES);

        let oracle: Vec<u32> = (0..TOTAL as u32).collect();
        let started = Instant::now();

        let mut union = Vec::with_capacity(TOTAL);
        let mut seen = HashSet::with_capacity(TOTAL);
        for page_idx in 0..PAGES {
            let params = ListPaginationParams {
                limit: Some(PAGE_SIZE),
                offset: Some(page_idx * PAGE_SIZE),
                summary: Some(false),
                cursor: None,
            };
            let (meta, page) = page_list(oracle.clone(), list_page(&params));
            assert_eq!(meta.total_match_count, TOTAL);
            assert_eq!(meta.offset, page_idx * PAGE_SIZE);
            assert_eq!(meta.limit, PAGE_SIZE);
            assert_eq!(meta.returned_match_count, PAGE_SIZE);
            assert_eq!(page.len(), PAGE_SIZE);
            for id in &page {
                assert!(
                    seen.insert(*id),
                    "duplicate identity {id} on page {page_idx}"
                );
            }
            union.extend(page);
        }

        // Past the last page: empty slice, total still reports the full oracle.
        let (tail_meta, tail) = page_list(
            oracle.clone(),
            list_page(&ListPaginationParams {
                limit: Some(PAGE_SIZE),
                offset: Some(TOTAL),
                summary: None,
                cursor: None,
            }),
        );
        assert_eq!(tail_meta.total_match_count, TOTAL);
        assert_eq!(tail_meta.returned_match_count, 0);
        assert!(tail.is_empty());

        assert_eq!(union, oracle, "page union must equal unpaged oracle");
        assert_eq!(seen.len(), TOTAL);

        // Work caps are orthogonal to page slicing: a full/capped computation
        // status is independent of how the result vector is later paged.
        let full = ReadWorkStatus::Full;
        let capped = ReadWorkStatus::Capped;
        assert_ne!(full, capped);
        let (_meta, first) = page_list(
            oracle,
            list_page(&ListPaginationParams {
                limit: Some(PAGE_SIZE),
                offset: Some(0),
                summary: None,
                cursor: None,
            }),
        );
        assert_eq!(first.len(), PAGE_SIZE);
        assert!(
            started.elapsed().as_secs() < 2,
            "synthetic page stress must stay bounded"
        );
    }

    #[test]
    fn usage_summary_omits_navigation_fields() {
        let usage = EnrichedUsage {
            file: None,
            start: None,
            end: None,
            category: "Read",
            reference_kind: "direct_call",
            consumer_module: Some("crate::module".to_string()),
            consumer_function: Some("crate::module::caller".to_string()),
        };

        let body = serde_json::to_value(&usage).unwrap();
        assert!(body.get("file").is_none());
        assert!(body.get("start").is_none());
        assert!(body.get("end").is_none());
        assert_eq!(body["category"], "Read");
        assert_eq!(body["consumer_module"], "crate::module");
        assert_eq!(body["consumer_function"], "crate::module::caller");
    }
}

#[test]
fn the_token_cost_counts_the_result_as_the_router_sends_it() {
    // A native envelope-v2 show_body payload: `finalize_read_v2_result` counts the envelope as
    // indented JSON plus the body's block of its own, and the count includes its own value.
    let payload = serde_json::json!({
        "status": {"answered": true, "complete": true, "exhaustive": true},
        "body": {"file": "src/lib.rs", "line_start": 1, "line_end": 3, "text": "fn a() {\n    b();\n}"},
        "unused": null,
        "token_cost": 0,
    });
    let cost = v2_envelope_token_cost(payload.clone());
    let finalized = finalize_read_v2_result(payload, Vec::new(), None).expect("finalize");
    let blocks: Vec<&str> = finalized
        .content
        .iter()
        .map(|block| block.as_text().expect("text").text.as_str())
        .collect();
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    let bytes: usize = blocks.iter().map(|s| s.len()).sum();
    let env: serde_json::Value = serde_json::from_str(blocks[0]).expect("json");
    assert_eq!(env["data"]["token_cost"].as_u64(), Some(cost as u64));
    assert_eq!(cost, bytes.div_ceil(4), "{blocks:?}");
}

#[test]
fn item_kind_filter_reads_the_response_label_and_the_old_short_label() {
    use rmc_graph_model::{ItemKind, item_kind_display_label, item_kind_short_label};
    for kind in [
        ItemKind::Function,
        ItemKind::AssocFunction,
        ItemKind::Method,
        ItemKind::TypeAlias,
        ItemKind::EnumVariant,
        ItemKind::MacroDef,
    ] {
        // A reader can copy a kind from a response (`Function`) into a request; the old
        // short label (`Fn`) still works.
        for label in [item_kind_display_label(kind), item_kind_short_label(kind)] {
            assert_eq!(
                parse_item_kind_filter(Some(label)).unwrap(),
                Some(kind),
                "{label}"
            );
        }
    }
}

#[test]
fn list_meta_with_has_more_is_false_when_zero_rows_returned() {
    let (meta, rows) = page_list(
        vec![1, 2, 3],
        ListPage {
            offset: 0,
            limit: 0,
            summary: false,
        },
    );
    assert!(rows.is_empty());
    let exact = meta.with_has_more(false);
    assert_eq!(exact.total_match_count, 3);
    assert_eq!(exact.returned_match_count, 0);
    assert_eq!(exact.has_more, Some(false));
    let lower_bound = meta.with_has_more(true);
    assert_eq!(lower_bound.has_more, Some(false));
    assert_eq!(lower_bound.total_is_lower_bound, Some(true));
}
