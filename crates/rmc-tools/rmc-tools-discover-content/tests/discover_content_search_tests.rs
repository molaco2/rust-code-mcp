//! output-9 step 2: the semantic leg of `by_content`, its score floor, and the bound of its total.

use super::*;
use rmc_graph_model::NodeId;

fn hit(name: &str, score: f32) -> NodeHit {
    NodeHit {
        node_id: NodeId::from_components(&["hit", name]),
        qualified_name: name.to_string(),
        item_kind: None,
        file: "src/lib.rs".to_string(),
        span: (0, 10),
        score,
        role: CodeRole::Production,
    }
}

fn page(offset: usize, limit: usize) -> ListPage {
    ListPage {
        offset,
        limit,
        summary: false,
    }
}

/// A hit at or under the floor goes before the fusion: a negative cosine says that the item is
/// not like the query, and RRF would rank it by its position only.
#[test]
fn the_semantic_floor_removes_hits_at_or_under_zero() {
    let plan = SemanticContentRead::for_page(page(0, 10));
    let (kept, read) =
        apply_semantic_floor(plan, vec![hit("a", 0.42), hit("b", 0.0), hit("c", -0.0354)]);
    assert_eq!(
        kept.iter()
            .map(|hit| hit.qualified_name.as_str())
            .collect::<Vec<_>>(),
        ["a"]
    );
    assert_eq!(
        read,
        SemanticLegRead {
            cap: CONTENT_FETCH,
            read: 3,
            below_floor: 2,
            capped: false,
            grows: true,
        }
    );
    assert!(!read.capped());
}

/// kNN fix 5.5: a semantic read is capped only when a `(cap + 1)`-th probe hit exists and scores
/// strictly over [`SEMANTIC_SCORE_FLOOR`]. Getting `cap` hits, or a `(cap + 1)`-th hit at or
/// under the floor, proves that no more hits over the floor exist.
#[test]
fn a_semantic_leg_is_capped_only_when_every_read_hit_is_over_the_floor() {
    let plan = SemanticContentRead::for_page(page(0, 10));
    let full = (0..=CONTENT_FETCH)
        .map(|index| hit(&format!("item_{index}"), 0.5))
        .collect::<Vec<_>>();
    let (kept, read) = apply_semantic_floor(plan, full.clone());
    assert_eq!(kept.len(), CONTENT_FETCH);
    assert!(read.capped());

    // Exactly `cap` hits (no probe hit): proves the scope has no more items.
    let (_, exact) = apply_semantic_floor(plan, full[..CONTENT_FETCH].to_vec());
    assert!(!exact.capped());

    // Probe hit at 0.0 or negative: proves no more items pass the floor.
    let mut probe_zero = full.clone();
    probe_zero[CONTENT_FETCH].score = 0.0;
    let (kept, read) = apply_semantic_floor(plan, probe_zero);
    assert_eq!(kept.len(), CONTENT_FETCH);
    assert_eq!(read.below_floor, 0);
    assert!(!read.capped());

    let mut with_negative = full;
    with_negative[CONTENT_FETCH - 1].score = -0.01;
    with_negative[CONTENT_FETCH].score = -0.02;
    let (_, read) = apply_semantic_floor(plan, with_negative);
    assert!(!read.capped());
}

/// kNN fix 5.5: `SemanticContentRead::for_page` uses `CONTENT_FETCH` (50) for every page up to
/// rank 50, grows to `offset + limit` for deeper pages, and clamps at `CONTENT_FETCH_MAX` (500).
#[test]
fn a_semantic_content_read_clamps_to_default_and_max_and_grows_until_max() {
    let first = SemanticContentRead::for_page(page(0, 10));
    assert_eq!(
        first,
        SemanticContentRead {
            size: CONTENT_FETCH,
            grows: true,
        }
    );
    assert_eq!(first.fetch_top_k(), CONTENT_FETCH + 1);

    let boundary = SemanticContentRead::for_page(page(40, 10));
    assert_eq!(boundary, first);

    let deep = SemanticContentRead::for_page(page(50, 10));
    assert_eq!(
        deep,
        SemanticContentRead {
            size: 60,
            grows: true,
        }
    );
    assert_eq!(deep.fetch_top_k(), 61);

    let deep_five = SemanticContentRead::for_page(page(50, 5));
    assert_eq!(
        deep_five,
        SemanticContentRead {
            size: 55,
            grows: true,
        }
    );

    let at_max = SemanticContentRead::for_page(page(495, 10));
    assert_eq!(
        at_max,
        SemanticContentRead {
            size: CONTENT_FETCH_MAX,
            grows: false,
        }
    );
    assert_eq!(at_max.fetch_top_k(), CONTENT_FETCH_MAX + 1);

    let past_max = SemanticContentRead::for_page(page(500, 5));
    assert_eq!(past_max, at_max);

    let overflow = SemanticContentRead::for_page(page(usize::MAX, 10));
    assert_eq!(overflow, at_max);
}

/// kNN fix 5.5: deep semantic pages keep `total_is_lower_bound` and `has_more` accurate across
/// normal pages, the 500 hard cap, post-retrieval filters, and hybrid fusion.
#[test]
fn content_list_meta_and_metadata_handle_deep_pages_cap_500_and_filters() {
    let make_meta = |offset: usize, limit: usize, returned: usize| ListMeta {
        total_match_count: 0,
        offset,
        limit,
        summary: false,
        returned_match_count: returned,
        has_more: None,
        total_is_lower_bound: None,
        order_by: None,
    };

    // Boundary page at 50: next page (50, 10) grows past 50.
    let read_50 = SemanticLegRead {
        cap: 50,
        read: 50,
        below_floor: 0,
        capped: true,
        grows: true,
    };
    let meta = content_list_meta(make_meta(40, 10, 10), 50, Some(read_50), None);
    assert_eq!(meta.total_match_count, 50);
    assert_eq!(meta.total_is_lower_bound, Some(true));
    assert_eq!(meta.has_more, Some(true));
    let md = content_mode_metadata(ByContentKind::Semantic, Some(read_50), None);
    assert_eq!(
        md["total_bound"],
        "the semantic leg read its cap of the best 50 items"
    );

    // Deep page at 60: reports 60 in total_bound and still has_more.
    let read_60 = SemanticLegRead {
        cap: 60,
        read: 60,
        below_floor: 0,
        capped: true,
        grows: true,
    };
    let meta = content_list_meta(make_meta(50, 10, 10), 60, Some(read_60), None);
    assert_eq!(meta.total_match_count, 60);
    assert_eq!(meta.total_is_lower_bound, Some(true));
    assert_eq!(meta.has_more, Some(true));
    let md = content_mode_metadata(ByContentKind::Semantic, Some(read_60), None);
    assert_eq!(
        md["total_bound"],
        "the semantic leg read its cap of the best 60 items"
    );

    // Hard cap at 500: last page (495, 10) returns 5 rows, keeps total_is_lower_bound, ends
    // paging (`has_more: false`), and does not emit a false filter-drop PartialCoverage.
    let read_500 = SemanticLegRead {
        cap: CONTENT_FETCH_MAX,
        read: CONTENT_FETCH_MAX,
        below_floor: 0,
        capped: true,
        grows: false,
    };
    let meta_495 = content_list_meta(make_meta(495, 10, 5), 500, Some(read_500), None);
    assert_eq!(meta_495.total_match_count, 500);
    assert_eq!(meta_495.total_is_lower_bound, Some(true));
    assert_eq!(meta_495.has_more, Some(false));
    assert_eq!(
        bounded_read_can_miss_rows(None, Some(read_500), 500, 505),
        None
    );
    let md_500 = content_mode_metadata(ByContentKind::Semantic, Some(read_500), None);
    assert_eq!(
        md_500["total_bound"],
        "the semantic leg read its cap of the best 500 items"
    );

    // Past the hard cap (500, 5): 0 returned, total 500 lower bound, has_more false.
    let meta_500 = content_list_meta(make_meta(500, 5, 0), 500, Some(read_500), None);
    assert_eq!(meta_500.total_match_count, 500);
    assert_eq!(meta_500.total_is_lower_bound, Some(true));
    assert_eq!(meta_500.has_more, Some(false));

    // Post-retrieval filters kept only 3 rows out of 50 on page (0, 10): total is a lower bound,
    // `has_more` is false because next page (3, 10) would clamp to the same 50-item read and
    // return 0 rows, and `bounded_read_can_miss_rows` reports the 50-item read cap.
    let meta_filtered = content_list_meta(make_meta(0, 10, 3), 3, Some(read_50), None);
    assert_eq!(meta_filtered.total_match_count, 3);
    assert_eq!(meta_filtered.total_is_lower_bound, Some(true));
    assert_eq!(meta_filtered.has_more, Some(false));
    let reason = bounded_read_can_miss_rows(None, Some(read_50), 3, 10).expect("can miss rows");
    assert!(
        reason.contains("the best 50 items") && reason.contains("kept 3 rows"),
        "{reason}"
    );

    // Post-retrieval filters on a deep page (50, 10) that kept 3 rows out of 60: names 60.
    let meta_deep_filtered = content_list_meta(make_meta(50, 10, 0), 3, Some(read_60), None);
    assert_eq!(meta_deep_filtered.total_is_lower_bound, Some(true));
    assert_eq!(meta_deep_filtered.has_more, Some(false));
    let deep_reason =
        bounded_read_can_miss_rows(None, Some(read_60), 3, 60).expect("can miss rows");
    assert!(deep_reason.contains("the best 60 items"), "{deep_reason}");

    // Hybrid at the 500 semantic cap: exhausted BM25 ends paging; unexhausted BM25 keeps paging.
    let bm25_done = OverFetch {
        window: 100,
        exhausted: true,
        stopped_at_max: false,
    };
    let bm25_open = OverFetch {
        window: 600,
        exhausted: false,
        stopped_at_max: false,
    };
    let hybrid_done =
        content_list_meta(make_meta(495, 10, 5), 500, Some(read_500), Some(bm25_done));
    assert_eq!(hybrid_done.total_is_lower_bound, Some(true));
    assert_eq!(hybrid_done.has_more, Some(false));

    let hybrid_open =
        content_list_meta(make_meta(495, 10, 5), 500, Some(read_500), Some(bm25_open));
    assert_eq!(hybrid_open.total_is_lower_bound, Some(true));
    assert_eq!(hybrid_open.has_more, Some(true));
    let hybrid_md = content_mode_metadata(ByContentKind::Hybrid, Some(read_500), Some(bm25_open));
    let bound = hybrid_md["total_bound"].as_str().unwrap();
    assert!(
        bound.contains("the best 500 items") && bound.contains("BM25 window read 600 chunks"),
        "{bound}"
    );
}

/// The metadata says why the total is a lower bound when a leg stopped at its read cap, and gives
/// the floor of a semantic leg with the hits that it dropped. On-point slice 1 (proposal 7.1.5): it
/// does not echo the mode or repeat the fixed prose of the schema (`reads`, `score_semantics`),
/// so a full scan with no dropped hit has no metadata. On-point slice 5 (defects `01 I-10`,
/// `03 I-5`): the flag itself is `list_meta.total_is_lower_bound`.
#[test]
fn the_mode_metadata_marks_a_capped_total_as_a_lower_bound() {
    let capped = SemanticLegRead {
        cap: CONTENT_FETCH,
        read: CONTENT_FETCH,
        below_floor: 0,
        capped: true,
        grows: true,
    };
    let semantic = content_mode_metadata(ByContentKind::Semantic, Some(capped), None);
    assert!(semantic.get("reads").is_none(), "{semantic:#}");
    assert!(semantic.get("requested_mode").is_none(), "{semantic:#}");
    assert!(
        semantic.get("semantic_score_floor").is_none(),
        "{semantic:#}"
    );
    assert!(
        semantic.get("total_is_lower_bound").is_none(),
        "{semantic:#}"
    );
    assert!(semantic["total_bound"].is_string(), "{semantic:#}");
    assert!(total_is_lower_bound(Some(capped), None));
    assert!(semantic.get("semantic_below_floor").is_none());

    let floored = SemanticLegRead {
        cap: CONTENT_FETCH,
        read: 12,
        below_floor: 4,
        capped: false,
        grows: true,
    };
    let bm25_open = OverFetch {
        window: 24,
        exhausted: false,
        stopped_at_max: false,
    };
    let hybrid = content_mode_metadata(ByContentKind::Hybrid, Some(floored), Some(bm25_open));
    assert_eq!(hybrid["semantic_below_floor"], 4);
    assert_eq!(hybrid["semantic_score_floor"], 0.0);
    assert!(total_is_lower_bound(Some(floored), Some(bm25_open)));
    assert!(
        hybrid["total_bound"]
            .as_str()
            .unwrap()
            .contains("BM25 window read 24 chunks"),
        "{hybrid:#}"
    );

    let bm25_done = OverFetch {
        window: 24,
        exhausted: true,
        stopped_at_max: false,
    };
    let text = content_mode_metadata(ByContentKind::Text, None, Some(bm25_done));
    assert_eq!(text, serde_json::json!({}), "{text:#}");
    assert!(!total_is_lower_bound(None, Some(bm25_done)));
    let literal = content_mode_metadata(ByContentKind::ExactLiteral, None, None);
    assert_eq!(literal, serde_json::json!({}), "{literal:#}");
}

/// output-9 step 8: the preview of a literal match is the line that holds the match, with its
/// indentation trimmed, so the match is always in it.
#[test]
fn a_literal_preview_is_the_line_of_the_match() {
    let window = "use std::sync::Arc;\n    use domain::{SessionId, TurnId};\nfn next() {}\n";
    let start = window.find("SessionId").unwrap();
    let preview = literal_line_preview(window, 0, false, start, start + "SessionId".len());
    assert_eq!(preview.as_deref(), Some("use domain::{SessionId, TurnId};"));
}

/// output-9 step 8: a search window that starts in the middle of a line gives a preview that
/// starts at a word end with `…`, not with a cut word.
#[test]
fn a_literal_preview_of_a_cut_window_starts_at_a_word_end() {
    // The file line is `pub(crate) session_id: SessionId,`; the window starts at its `b`.
    let window = "b(crate) session_id: SessionId,\n}\n";
    let start = window.find("SessionId").unwrap();
    let preview = literal_line_preview(window, 100, true, 100 + start, 100 + start + 9);
    assert_eq!(preview.as_deref(), Some("… session_id: SessionId,"));
}

/// output-9 step 8: a long line is cut around the match at word ends, with `…` at each cut.
#[test]
fn a_long_literal_line_is_cut_around_the_match() {
    let words = "word ".repeat(60);
    let window = format!("{words}NEEDLE {words}\n");
    let start = window.find("NEEDLE").unwrap();
    let preview = literal_line_preview(&window, 0, false, start, start + 6).expect("preview");
    assert!(preview.starts_with("… "), "{preview}");
    assert!(preview.ends_with(" …"), "{preview}");
    assert!(preview.contains("NEEDLE"), "{preview}");
    assert!(
        !preview.contains("wor …") && !preview.starts_with("… ord"),
        "{preview}"
    );
    assert!(
        preview.chars().count() <= LITERAL_PREVIEW_CHARS + 4,
        "{preview}"
    );
    // A match outside the window gives no preview.
    assert_eq!(literal_line_preview("abc", 10, false, 2, 3), None);
}

/// output-9 step 8: `by_content` counts the rows that each content filter of the request removed,
/// also when a filter removed nothing. On-point slice 1 (proposal 7.1.5, defect `03 I-10`): the
/// filters themselves are not echoed; the echo showed an ignored `filters.test` as applied.
#[test]
fn the_content_filters_give_their_removed_rows_without_an_echo() {
    use crate::params::ByContentFilters;
    use crate::params::CrateTargetKind;
    let params = ByContentParams {
        query: "transcript record".to_string(),
        kind: ByContentKind::Text,
        scope: None,
        embedding_profile: None,
        filters: ByContentFilters {
            path_contains: Some("crates/agent".to_string()),
            item_kinds: vec!["function".to_string()],
            target_kinds: vec![CrateTargetKind::Lib],
            test: None,
        },
        include_tests: None,
        include_examples: None,
    };
    let mut removed = super::super::content_candidates::content_filter_counts(&params);
    assert_eq!(removed.len(), 3, "{removed:?}");
    removed.insert("item_kinds", 4);
    let mut metadata = content_mode_metadata(ByContentKind::Text, None, None);
    add_content_filter_metadata(&mut metadata, &params.filters, &removed);
    assert!(metadata.get("filters").is_none(), "{metadata:#}");
    assert_eq!(metadata["removed_by_filter"]["item_kinds"], 4);
    assert_eq!(metadata["removed_by_filter"]["path_contains"], 0);
    // No content filter: neither field.
    let plain = ByContentParams {
        filters: ByContentFilters::default(),
        ..params
    };
    let mut metadata = content_mode_metadata(ByContentKind::Text, None, None);
    add_content_filter_metadata(
        &mut metadata,
        &plain.filters,
        &super::super::content_candidates::content_filter_counts(&plain),
    );
    assert!(metadata.get("filters").is_none() && metadata.get("removed_by_filter").is_none());
}

/// G11: a BM25 read that fails is never a proved-empty answer. `read_bm25_leg` keeps the rows
/// read before the failure, reports that it did not read every match, and gives a
/// `partial_coverage` diagnostic, which makes the answer not exhaustive.
#[test]
fn failed_bm25_leg_is_partial_coverage_not_proved_empty() {
    let rows: Vec<u32> = (0..100).collect();
    let fetch = |window: usize| {
        if window > 3 {
            Err("the reader failed")
        } else {
            Ok(rows.iter().take(window).copied().collect::<Vec<_>>())
        }
    };
    let (read, over_fetch, diagnostic) = read_bm25_leg(1, fetch, |_| 0);
    assert_eq!(read.len(), 3, "the rows read before the failure stay");
    assert!(!over_fetch.exhausted, "{over_fetch:?}");
    let Some(DiscoverDiagnostic::PartialCoverage { mode, reason }) = diagnostic else {
        panic!("a failed read must be partial coverage: {diagnostic:?}");
    };
    assert_eq!(mode, "by_content");
    assert!(
        reason.contains("the reader failed") && reason.contains("3 chunks"),
        "{reason}"
    );

    let (_, over_fetch, diagnostic) = read_bm25_leg(1, |w| fetch(w.min(3)), |_| 0);
    assert!(
        over_fetch.exhausted && diagnostic.is_none(),
        "a full read stays a proof"
    );
}

/// End-to-end tests of `by_content` on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use crate::params::{DiscoverParams, DiscoverRequest};
    use rmc_graph_model::{NodeId, NodeKind};
    use rmc_graph_similarity::QueryVectorCache;
    use rmc_runtime::project_paths::{ProjectPaths, resolve_embedding_backend_for_mcp};
    use rmc_tools_test_support::on_point_fixture::{
        MOCK_EMBEDDING_DIM, MockOpenRouter, OnPoint, VOYAGE_PROFILE, off_runtime, on_point,
        v2_flat_json,
    };
    use serde_json::{Value, json};
    use std::sync::OnceLock;

    /// The shared fixture, with a mock Voyage vector cached for every item.
    fn embedded() -> &'static OnPoint {
        static EMBEDDED: OnceLock<usize> = OnceLock::new();
        let fixture = on_point();
        EMBEDDED.get_or_init(|| off_runtime(|| embed(fixture)));
        fixture
    }

    fn embed(fixture: &OnPoint) -> usize {
        let _openrouter = MockOpenRouter::start();
        let backend = resolve_embedding_backend_for_mcp(Some(VOYAGE_PROFILE), fixture.root())
            .expect("voyage backend");
        let generator =
            rmc_engine_embeddings::EmbeddingGenerator::with_backend(backend).expect("generator");
        let snapshot = fixture.snapshot();
        let rtxn = snapshot.read_txn().expect("read txn");
        let items: Vec<NodeId> = rtxn
            .nodes()
            .expect("nodes")
            .map(|entry| entry.expect("node"))
            .filter(|(_, node)| {
                node.kind == NodeKind::Item && node.file.is_some() && node.span.is_some()
            })
            .map(|(id, _)| id)
            .collect();
        drop(rtxn);
        let prepared =
            rmc_graph_similarity::prepare_embeddings_for(&snapshot, &items, generator.backend())
                .expect("prepare embeddings");
        let resolved = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(rmc_graph_similarity::embed_prepared_embeddings(
                prepared, &generator,
            ))
            .expect("embed through the mock server");
        rmc_graph_similarity::write_embedding_cache(
            &snapshot,
            &resolved.embedder_version,
            &resolved.writes,
        )
        .expect("write the embedding cache");
        resolved.embeddings.len()
    }

    fn semantic_names(response: &Value) -> Vec<String> {
        response["candidates"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row["qualified_name"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One `discover` call on `fixture` (`request` and top-level keys such as `offset`), run as
    /// `rmc-tools-discover/src/discover.rs` runs `by_content`: the BM25 index is brought up to
    /// date first, then the mode handler of this crate answers.
    fn discover_on(fixture: &OnPoint, mut arguments: Value) -> Value {
        arguments["workspace"] = Value::from(fixture.directory());
        let params: DiscoverParams = match serde_json::from_value(arguments) {
            Ok(params) => params,
            Err(error) => {
                return json!({ "error": { "code": -32602, "message": error.to_string() } });
            }
        };
        let DiscoverRequest::ByContent(content) = params.request else {
            panic!("not a by_content request");
        };
        let runtime = fixture.runtime();
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let bm25_backend = rmc_runtime::defaults::automatic_embedding_backend();
        let bm25_paths = ProjectPaths::from_directory(fixture.root(), &bm25_backend);
        let guard = tokio
            .block_on(rmc_runtime::ensure_bm25_fresh(
                fixture.guard(),
                runtime.workspace_locks(),
                runtime.artifact_root(),
                &bm25_paths.tantivy_rel,
                runtime.build_input_policy(),
                runtime.search_cache(),
            ))
            .expect("index the fixture with BM25")
            .into_guard();
        let directory = fixture.directory();
        let backend =
            resolve_embedding_backend_for_mcp(content.embedding_profile.as_deref(), fixture.root())
                .expect("backend");
        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        let page = crate::response::list_page(&params.pagination);
        let response = tokio.block_on(super::by_content(
            &directory,
            guard.workspace_root(),
            fixture.root(),
            &paths,
            &backend,
            &readiness,
            content,
            page,
            None,
            runtime,
        ));
        v2_flat_json(response.and_then(|mut response| {
            crate::discover::response::finalize_response(&mut response, std::time::Instant::now());
            crate::response::json_result_with_lines(&response, readiness.snapshot)
        }))
    }

    /// One BM25 text page of `query` on the shared fixture.
    fn text_page(query: &str, offset: usize, limit: usize) -> Vec<String> {
        let response = discover_on(
            on_point(),
            json!({
                "offset": offset,
                "limit": limit,
                "request": { "mode": "by_content", "params": { "query": query, "kind": "text" } },
            }),
        );
        assert!(response["error"].is_null(), "{response:#}");
        response["candidates"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .map(|row| match row["qualified_name"].as_str() {
                        Some(name) => name.to_owned(),
                        None => format!("{}:{}", row["file"], row["line_start"]),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// G11: a query that the strict parser rejects is read as its plain terms, with a notice that
    /// names them; a query with no term, or only excluded terms, is refused before any index
    /// work instead of being answered as a proved-empty list.
    #[test]
    fn operator_query_reads_as_plain_terms_with_a_notice() {
        let ask = |query: &str| {
            discover_on(
                on_point(),
                json!({
                    "request": { "mode": "by_content", "params": { "query": query, "kind": "text" } },
                }),
            )
        };
        let response = ask("paths::record");
        assert!(response["error"].is_null(), "{response:#}");
        assert!(!semantic_names(&response).is_empty(), "{response:#}");
        let notice = response["diagnostics"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == "request_notice"))
            .unwrap_or_else(|| panic!("a plain-terms notice: {response:#}"));
        assert_eq!(notice["notice"], "query_read_as_plain_terms", "{notice:#}");
        assert_eq!(notice["applied"], "paths record", "{notice:#}");
        for (query, message) in [
            ("::", "no search terms"),
            ("->", "no search terms"),
            ("-record", "only excludes"),
        ] {
            let refused = ask(query);
            let error = &refused["error"];
            assert!(
                error["message"].as_str().unwrap_or("").contains(message),
                "{refused:#}"
            );
            assert_eq!(
                error["data"]["field"], "request.params.query",
                "{refused:#}"
            );
        }
    }

    #[test]
    fn positive_two_text_pages_of_five_tile_one_page_of_ten() {
        let mut pages = text_page("record", 0, 5);
        pages.extend(text_page("record", 5, 5));
        assert_eq!(pages, text_page("record", 0, 10));
    }

    #[test]
    fn defect_03_i_4_text_pages_of_one_row_tile_the_whole_list() {
        // The BM25 window is 3 × (offset + limit) chunks; an item's score summed its chunks in
        // the window, so every page re-ranked. Slice 5: an item scores its best chunk.
        let whole = text_page("record", 0, 50);
        assert!(whole.len() > 5, "{whole:#?}");
        let pages: Vec<String> = (0..whole.len())
            .flat_map(|offset| text_page("record", offset, 1))
            .collect();
        assert_eq!(pages, whole, "pages of one row, against the list of 50");
    }

    /// On-point slice 5 (defects `01 I-10`, `03 I-5`): `list_meta` of a text page says whether a
    /// next page exists and whether the total is a lower bound.
    #[test]
    fn a_text_page_says_whether_more_rows_exist() {
        let response = discover_on(
            on_point(),
            json!({
                "offset": 0,
                "limit": 1,
                "request": { "mode": "by_content", "params": { "query": "record", "kind": "text" } },
            }),
        );
        let page = &response["page"];
        assert_eq!(page["has_more"], true, "{response:#}");
        let total = page["total"].as_u64().unwrap_or(0);
        assert!(
            total > 1 || page["total_is_lower_bound"] == true,
            "{response:#}"
        );
    }

    /// On-point slice 5b (defect `03 I-8`): an exact literal match on a const's own line names the
    /// const (paths.rs:7, `pub const STORE_DIR_ENV: &str = "ON_POINT_STORE_DIR";`).
    #[test]
    fn defect_03_i_8_a_literal_on_a_const_line_names_the_const() {
        let response = discover_on(
            on_point(),
            json!({
                "request": {
                    "mode": "by_content",
                    "params": { "query": "ON_POINT_STORE_DIR", "kind": "exact_literal" },
                },
            }),
        );
        assert!(response["error"].is_null(), "{response:#}");
        let row = response["candidates"]
            .as_array()
            .and_then(|rows| {
                rows.iter()
                    .find(|row| row["file"] == "crates/config/src/paths.rs")
                    .cloned()
            })
            .unwrap_or_else(|| panic!("the paths.rs match: {response:#}"));
        assert_eq!(
            row["qualified_name"], "config::paths::STORE_DIR_ENV",
            "{row:#}"
        );
        assert_eq!(row["line_start"], 7, "{row:#}");
    }

    fn semantic_page(fixture: &OnPoint, query: &str, offset: usize, limit: usize) -> Value {
        discover_on(
            fixture,
            json!({
                "offset": offset,
                "limit": limit,
                "request": {
                    "mode": "by_content",
                    "params": {
                        "query": query,
                        "kind": "semantic",
                        "embedding_profile": VOYAGE_PROFILE,
                        "include_tests": true,
                        "include_examples": true,
                    },
                },
            }),
        )
    }

    /// kNN fix 5.5: semantic `by_content` reads one 50-item list for ranks 1..=50, extends the
    /// read to `offset + limit` (up to 500) for deeper pages, and preserves exact prefix,
    /// `total_is_lower_bound`, `has_more`, and `total_bound` semantics.
    #[test]
    fn knn_5_5_semantic_by_content_pages_cleanly_past_content_fetch() {
        let fixture = embedded();
        let _openrouter = MockOpenRouter::start();
        let backend = resolve_embedding_backend_for_mcp(Some(VOYAGE_PROFILE), fixture.root())
            .expect("voyage backend");
        let query = "knn 5.5 semantic deep paging fixture query";
        // Store a dense positive unit vector in the artifact query-vector cache so every
        // non-negative mock item vector scores strictly over SEMANTIC_SCORE_FLOOR with 0 network
        // calls.
        let unit = 1.0f32 / (MOCK_EMBEDDING_DIM as f32).sqrt();
        let query_vec = vec![unit; MOCK_EMBEDDING_DIM];
        let cache =
            rmc_runtime::ArtifactQueryVectors::new(fixture.runtime().artifact_root().clone());
        cache.store(&backend.identity(), query, &query_vec);

        let all = semantic_page(fixture, query, 0, super::CONTENT_FETCH_MAX);
        assert!(all["error"].is_null(), "{all:#}");
        let all_names = semantic_names(&all);
        assert!(
            all_names.len() > super::CONTENT_FETCH + 5,
            "fixture must have > 55 embedded items so deep paging past 50 is exercised, got {}: {all:#}",
            all_names.len()
        );
        assert_eq!(all["page"]["total"], all_names.len(), "{all:#}");
        assert!(
            all["page"]["total_is_lower_bound"].is_null(),
            "whole fixture fits under 500: {all:#}"
        );
        assert_eq!(all["page"]["has_more"], false, "{all:#}");
        assert_eq!(
            all["summary"]["mode_metadata"]["query_vector"], "cached",
            "{all:#}"
        );

        // Page 1 (0..10): reads default 50-item list, marked lower bound with has_more=true.
        let p1 = semantic_page(fixture, query, 0, 10);
        assert_eq!(semantic_names(&p1), all_names[0..10], "{p1:#}");
        assert_eq!(p1["page"]["total"], super::CONTENT_FETCH, "{p1:#}");
        assert_eq!(p1["page"]["total_is_lower_bound"], true, "{p1:#}");
        assert_eq!(p1["page"]["has_more"], true, "{p1:#}");
        assert_eq!(
            p1["summary"]["mode_metadata"]["total_bound"],
            "the semantic leg read its cap of the best 50 items",
            "{p1:#}"
        );

        // Boundary page (40..50): same 50-item list, still has_more=true so a cursor steps to 50.
        let p_boundary = semantic_page(fixture, query, 40, 10);
        assert_eq!(
            semantic_names(&p_boundary),
            all_names[40..50],
            "{p_boundary:#}"
        );
        assert_eq!(
            p_boundary["page"]["total"],
            super::CONTENT_FETCH,
            "{p_boundary:#}"
        );
        assert_eq!(
            p_boundary["page"]["total_is_lower_bound"], true,
            "{p_boundary:#}"
        );
        assert_eq!(p_boundary["page"]["has_more"], true, "{p_boundary:#}");

        // Deep page past 50 (50..55): reads 55 items and continues the ranked prefix cleanly.
        let p_deep = semantic_page(fixture, query, 50, 5);
        assert_eq!(semantic_names(&p_deep), all_names[50..55], "{p_deep:#}");
        assert_eq!(p_deep["page"]["total"], 55, "{p_deep:#}");
        let more_past_55 = all_names.len() > 55;
        assert_eq!(
            p_deep["page"]["total_is_lower_bound"].as_bool() == Some(true),
            more_past_55,
            "{p_deep:#}"
        );
        assert_eq!(p_deep["page"]["has_more"], more_past_55, "{p_deep:#}");
        if more_past_55 {
            assert_eq!(
                p_deep["summary"]["mode_metadata"]["total_bound"],
                "the semantic leg read its cap of the best 55 items",
                "{p_deep:#}"
            );
        }
    }

    /// kNN fix 5.4: every `by_content(semantic)` row carries `match.strength` alongside
    /// `match.score`, page 2 (`offset: 3, limit: 3`) assigns identical strengths to ranks 4–6 as
    /// `limit: 10`, and `text` / `exact_literal` / `hybrid` rows omit `match.strength`.
    #[test]
    fn knn_5_4_semantic_rows_carry_page_invariant_strength_and_non_semantic_omit_it() {
        let fixture = embedded();
        let _openrouter = MockOpenRouter::start();
        let backend = resolve_embedding_backend_for_mcp(Some(VOYAGE_PROFILE), fixture.root())
            .expect("voyage backend");
        let query = "knn 5.4 semantic strength fixture query";
        // Deterministic non-uniform query vector cached in the artifact root (0 network calls).
        let mut query_vec = vec![0.0f32; MOCK_EMBEDDING_DIM];
        query_vec[0] = 0.8;
        query_vec[1] = 0.6;
        let cache =
            rmc_runtime::ArtifactQueryVectors::new(fixture.runtime().artifact_root().clone());
        cache.store(&backend.identity(), query, &query_vec);

        let whole = semantic_page(fixture, query, 0, 10);
        assert!(whole["error"].is_null(), "{whole:#}");
        let rows = whole["candidates"].as_array().expect("semantic candidates");
        assert!(rows.len() >= 6, "need at least 6 semantic rows: {whole:#}");
        let mut whole_strengths = Vec::with_capacity(rows.len());
        for row in rows {
            assert!(
                row["match"]["score"].is_f64(),
                "raw score must stay intact: {row:#}"
            );
            let strength = row["match"]["strength"]
                .as_str()
                .unwrap_or_else(|| panic!("every semantic row has match.strength: {row:#}"));
            assert!(
                matches!(strength, "strong" | "related" | "weak"),
                "unexpected match.strength `{strength}`: {row:#}"
            );
            whole_strengths.push((
                row["qualified_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                strength.to_owned(),
            ));
        }

        let page2 = semantic_page(fixture, query, 3, 3);
        let page2_rows = page2["candidates"].as_array().expect("page 2 candidates");
        assert_eq!(page2_rows.len(), 3, "{page2:#}");
        let page2_strengths: Vec<(String, String)> = page2_rows
            .iter()
            .map(|row| {
                (
                    row["qualified_name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    row["match"]["strength"]
                        .as_str()
                        .expect("page 2 match.strength")
                        .to_owned(),
                )
            })
            .collect();
        assert_eq!(
            page2_strengths,
            whole_strengths[3..6],
            "page 2 strengths must match ranks 4..6 of limit=10"
        );
        let whole_bands = &whole["summary"]["mode_metadata"]["strength_bands"];
        assert_eq!(whole_bands["scale"], "query_relative_cosine", "{whole:#}");
        assert!(whole_bands["top1"].is_f64(), "{whole_bands:#}");
        assert!(whole_bands["rank10"].is_f64(), "{whole_bands:#}");
        assert!(whole_bands["clear_peak"].is_boolean(), "{whole_bands:#}");
        assert!(whole_bands["related_min"].is_f64(), "{whole_bands:#}");
        assert_eq!(
            page2["summary"]["mode_metadata"]["strength_bands"], *whole_bands,
            "strength_bands must be page-invariant across pages"
        );

        // Non-semantic modes (`text`, `exact_literal`, `hybrid`) must NOT emit `match.strength`
        // or `summary.mode_metadata.strength_bands`.
        for (kind, mode_query, extra) in [
            ("text", "record", json!({})),
            ("exact_literal", "ON_POINT_STORE_DIR", json!({})),
            (
                "hybrid",
                query,
                json!({ "embedding_profile": VOYAGE_PROFILE }),
            ),
        ] {
            let mut params = json!({ "query": mode_query, "kind": kind });
            if let Some(obj) = extra.as_object() {
                for (k, v) in obj {
                    params[k] = v.clone();
                }
            }
            let resp = discover_on(
                fixture,
                json!({
                    "limit": 10,
                    "request": { "mode": "by_content", "params": params },
                }),
            );
            assert!(resp["error"].is_null(), "{kind}: {resp:#}");
            let mode_rows = resp["candidates"].as_array().expect("mode candidates");
            assert!(!mode_rows.is_empty(), "{kind} must return rows: {resp:#}");
            assert!(
                resp["summary"]["mode_metadata"]
                    .get("strength_bands")
                    .is_none(),
                "{kind} must not emit strength_bands: {resp:#}"
            );
            for row in mode_rows {
                assert!(
                    row["match"].get("strength").is_none(),
                    "{kind} row must not carry match.strength: {row:#}"
                );
            }
        }
    }

    /// Issue 02: when negative-cosine items are filtered below `semantic_score_floor: 0.0`,
    /// `by_content(semantic)` reports both `semantic_below_floor` and `strength_bands` when
    /// positive hits survive, and omits `strength_bands` when every item sits below the floor.
    #[test]
    fn issue_02_semantic_below_floor_and_strength_bands_coexist_cleanly() {
        let fixture = embedded();
        let _openrouter = MockOpenRouter::start();
        let backend = resolve_embedding_backend_for_mcp(Some(VOYAGE_PROFILE), fixture.root())
            .expect("voyage backend");
        let cache =
            rmc_runtime::ArtifactQueryVectors::new(fixture.runtime().artifact_root().clone());
        let run_semantic = |query: &str, query_vec: Vec<f32>| {
            cache.store(&backend.identity(), query, &query_vec);
            semantic_page(fixture, query, 0, 10)
        };

        // An all-negative query vector sends every non-negative mock item below `0.0`:
        // `semantic_below_floor` explains the empty list and `strength_bands` is omitted.
        let neg_unit = -1.0f32 / (MOCK_EMBEDDING_DIM as f32).sqrt();
        let all_below = run_semantic(
            "issue 02 all below floor query",
            vec![neg_unit; MOCK_EMBEDDING_DIM],
        );
        assert!(all_below["error"].is_null(), "{all_below:#}");
        assert!(
            all_below["candidates"]
                .as_array()
                .is_some_and(Vec::is_empty),
            "{all_below:#}"
        );
        let below_md = &all_below["summary"]["mode_metadata"];
        assert_eq!(below_md["semantic_score_floor"], 0.0, "{all_below:#}");
        assert!(
            below_md["semantic_below_floor"].as_u64() > Some(0),
            "{all_below:#}"
        );
        assert!(below_md.get("strength_bands").is_none(), "{all_below:#}");

        // A mixed-sign query vector drops negative-cosine items below `0.0` while keeping
        // positive hits, surfacing both `semantic_below_floor` and `strength_bands`.
        let mut mixed = vec![-0.02f32; MOCK_EMBEDDING_DIM];
        mixed[0] = 1.0;
        let partial = run_semantic("issue 02 partial below floor query", mixed);
        assert!(partial["error"].is_null(), "{partial:#}");
        let partial_rows = partial["candidates"].as_array().expect("candidates");
        assert!(!partial_rows.is_empty(), "{partial:#}");
        let partial_md = &partial["summary"]["mode_metadata"];
        assert_eq!(partial_md["semantic_score_floor"], 0.0, "{partial:#}");
        assert!(
            partial_md["semantic_below_floor"].as_u64() > Some(0),
            "{partial:#}"
        );
        let bands = &partial_md["strength_bands"];
        assert_eq!(bands["scale"], "query_relative_cosine", "{partial:#}");
        assert_eq!(
            bands["top1"], partial_rows[0]["match"]["score"],
            "{partial:#}"
        );
    }

    /// Gap 04b: `filters.item_kinds` pre-filters semantic KNN candidates before the top-K cap
    /// (`CONTENT_FETCH = 50`) so `struct` items ranked past 50 in an unfiltered query are still
    /// retrieved by both `by_content(semantic)` and `by_content(hybrid)` (with `vector_item`
    /// provenance) and receive valid `strength_bands`.
    #[test]
    fn gap_04b_semantic_and_hybrid_pre_filter_item_kinds_before_top_k() {
        let fixture = embedded();
        let _openrouter = MockOpenRouter::start();
        let backend = resolve_embedding_backend_for_mcp(Some(VOYAGE_PROFILE), fixture.root())
            .expect("voyage backend");
        let query = "record";
        let unit = 1.0f32 / (MOCK_EMBEDDING_DIM as f32).sqrt();
        let cache =
            rmc_runtime::ArtifactQueryVectors::new(fixture.runtime().artifact_root().clone());
        cache.store(&backend.identity(), query, &vec![unit; MOCK_EMBEDDING_DIM]);

        let all = semantic_page(fixture, query, 0, super::CONTENT_FETCH_MAX);
        let all_rows = all["candidates"].as_array().expect("all semantic rows");
        let top50: std::collections::HashSet<&str> = all_rows
            .iter()
            .take(super::CONTENT_FETCH)
            .filter_map(|row| row["qualified_name"].as_str())
            .collect();
        let crowded_out_structs: Vec<&str> = all_rows
            .iter()
            .skip(super::CONTENT_FETCH)
            .filter(|row| row["item_kind"] == "struct")
            .filter_map(|row| row["qualified_name"].as_str())
            .collect();
        assert!(
            !crowded_out_structs.is_empty(),
            "fixture must have at least one struct ranked past top-50 unfiltered"
        );
        let target_struct = crowded_out_structs[0];
        assert!(!top50.contains(target_struct));

        let run_filtered = |kind: &str| {
            discover_on(
                fixture,
                json!({
                    "limit": super::CONTENT_FETCH,
                    "request": {
                        "mode": "by_content",
                        "params": {
                            "query": query,
                            "kind": kind,
                            "embedding_profile": VOYAGE_PROFILE,
                            "include_tests": true,
                            "include_examples": true,
                            "filters": { "item_kinds": ["struct"] },
                        },
                    },
                }),
            )
        };

        let sem = run_filtered("semantic");
        assert!(sem["error"].is_null(), "{sem:#}");
        let sem_rows = sem["candidates"].as_array().expect("semantic struct rows");
        assert!(
            sem_rows.iter().all(|row| row["item_kind"] == "struct"),
            "{sem:#}"
        );
        assert!(
            sem_rows
                .iter()
                .any(|row| row["qualified_name"] == target_struct),
            "pre-filtered semantic must return struct `{target_struct}` crowded out of unfiltered top-50: {sem:#}"
        );
        assert_eq!(
            sem["summary"]["mode_metadata"]["removed_by_filter"]["item_kinds"], 0,
            "{sem:#}"
        );
        assert_eq!(
            sem["summary"]["mode_metadata"]["strength_bands"]["scale"], "query_relative_cosine",
            "{sem:#}"
        );
        assert_eq!(
            sem["summary"]["mode_metadata"]["strength_bands"]["top1"],
            sem_rows[0]["match"]["score"],
            "{sem:#}"
        );

        let hyb = run_filtered("hybrid");
        assert!(hyb["error"].is_null(), "{hyb:#}");
        let hyb_rows = hyb["candidates"].as_array().expect("hybrid struct rows");
        assert!(
            hyb_rows.iter().all(|row| row["item_kind"] == "struct"),
            "{hyb:#}"
        );
        let hit = hyb_rows
            .iter()
            .find(|row| row["qualified_name"] == target_struct)
            .unwrap_or_else(|| {
                panic!(
                    "pre-filtered hybrid must return crowded-out struct `{target_struct}`: {hyb:#}"
                )
            });
        let fused_from = hit["match"]["fused_from"]
            .as_array()
            .expect("hybrid fused_from");
        assert!(
            fused_from.iter().any(|src| src == "vector_item"),
            "hybrid hit `{target_struct}` must include vector_item leg: {hit:#}"
        );
    }

    /// Issue 35: `by_content(semantic | hybrid)` under a metered `cached_only` profile skips
    /// `OpenRouterEmbedder` construction when the query vector is already cached in
    /// `ArtifactQueryVectors`, succeeding offline with `OPENROUTER_API_KEY` unset and an
    /// unreachable base URL, while an uncached query still fails cleanly without HTTP.
    #[test]
    fn issue_35_by_content_semantic_and_hybrid_cached_query_succeed_offline_without_api_key() {
        use rmc_tools_test_support::OfflineOpenRouterGuard;

        let fixture = embedded();
        let backend = resolve_embedding_backend_for_mcp(Some(VOYAGE_PROFILE), fixture.root())
            .expect("voyage backend");
        let query = "issue 35 offline cached query";
        let unit = 1.0f32 / (MOCK_EMBEDDING_DIM as f32).sqrt();
        let cache =
            rmc_runtime::ArtifactQueryVectors::new(fixture.runtime().artifact_root().clone());
        cache.store(&backend.identity(), query, &vec![unit; MOCK_EMBEDDING_DIM]);

        // Ensure BM25 is fresh before entering the offline block.
        let _ = text_page("record", 0, 1);

        let _offline = OfflineOpenRouterGuard::new();

        let paths = ProjectPaths::from_directory(fixture.root(), &backend);
        let guard = fixture.guard();
        let evidence = fixture.evidence(&guard, &paths);
        let readiness = rmc_runtime::readiness::assess(&evidence, &backend);
        let search_cache = rmc_runtime::SearchRuntimeCache::new();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let page = crate::response::ListPage {
            offset: 0,
            limit: 10,
            summary: false,
        };

        for kind in ["semantic", "hybrid"] {
            let params: crate::params::ByContentParams = serde_json::from_value(json!({
                "query": query,
                "kind": kind,
                "embedding_profile": VOYAGE_PROFILE,
                "include_tests": true,
                "include_examples": true,
            }))
            .expect("by_content params");
            let response = rt
                .block_on(super::by_content(
                    &fixture.directory(),
                    guard.workspace_root(),
                    fixture.root(),
                    &paths,
                    &backend,
                    &readiness,
                    params,
                    page,
                    Some(&search_cache),
                    fixture.runtime(),
                ))
                .unwrap_or_else(|err| {
                    panic!("{kind} with cached query vector must succeed offline: {err:?}")
                });
            assert!(
                !response.candidates.is_empty(),
                "{kind} must return cached semantic hits offline"
            );
            let metadata = response
                .summary
                .as_ref()
                .and_then(|summary| summary.mode_metadata.as_ref())
                .expect("mode_metadata");
            assert_eq!(metadata["query_vector"], "cached", "{kind}: {metadata:#}");
            assert_eq!(metadata["vectors"], "cached_only", "{kind}: {metadata:#}");
            assert!(
                search_cache.is_empty(),
                "{kind} must not construct an embedding generator on cached query hit: {:?}",
                search_cache.status()
            );
        }

        // Uncached query with API key unset still returns the clean generator-init error.
        let uncached_params: crate::params::ByContentParams = serde_json::from_value(json!({
            "query": "issue 35 uncached query text",
            "kind": "semantic",
            "embedding_profile": VOYAGE_PROFILE,
        }))
        .expect("uncached params");
        let err = rt
            .block_on(super::by_content(
                &fixture.directory(),
                guard.workspace_root(),
                fixture.root(),
                &paths,
                &backend,
                &readiness,
                uncached_params,
                page,
                Some(&search_cache),
                fixture.runtime(),
            ))
            .expect_err("uncached query without OPENROUTER_API_KEY must fail cleanly");
        assert!(
            err.message
                .contains("Failed to initialize embedding generator"),
            "{err:?}"
        );
    }

    /// Issue 41 (M1): `by_content(hybrid)` floors the BM25 fusion window at `CONTENT_FETCH` (50)
    /// to match the semantic leg, so paging with the lean default `limit = 15` (pages 1 -> 2 -> 3)
    /// tiles the exact same RRF-ranked prefix as a single `limit = 45` call with 0 duplicates and
    /// 0 skipped rows.
    #[test]
    fn issue_41_hybrid_pagination_fuses_symmetric_top_50_pool_without_duplicates_or_skips() {
        let fixture = embedded();
        let _openrouter = MockOpenRouter::start();
        let backend = resolve_embedding_backend_for_mcp(Some(VOYAGE_PROFILE), fixture.root())
            .expect("voyage backend");
        let query = "record";
        let mut query_vec = vec![0.02f32; MOCK_EMBEDDING_DIM];
        query_vec[0] = 0.9;
        query_vec[1] = 0.4;
        let cache =
            rmc_runtime::ArtifactQueryVectors::new(fixture.runtime().artifact_root().clone());
        cache.store(&backend.identity(), query, &query_vec);

        let hybrid_page = |offset: usize, limit: usize| {
            discover_on(
                fixture,
                json!({
                    "offset": offset,
                    "limit": limit,
                    "request": {
                        "mode": "by_content",
                        "params": {
                            "query": query,
                            "kind": "hybrid",
                            "embedding_profile": VOYAGE_PROFILE,
                            "include_tests": true,
                            "include_examples": true,
                        },
                    },
                }),
            )
        };
        let row_keys = |resp: &Value| -> Vec<(String, String)> {
            resp["candidates"]
                .as_array()
                .expect("hybrid candidates")
                .iter()
                .map(|row| {
                    let name = row["qualified_name"]
                        .as_str()
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format!("{}:{}", row["file"], row["line_start"]));
                    let score = format!("{:.6}", row["match"]["score"].as_f64().unwrap_or(0.0));
                    (name, score)
                })
                .collect()
        };

        let p1 = hybrid_page(0, 15);
        assert!(p1["error"].is_null(), "{p1:#}");
        assert_eq!(p1["page"]["returned"], 15, "{p1:#}");
        assert_eq!(p1["page"]["has_more"], true, "{p1:#}");
        let next_off = p1["page"]["next_offset"].as_u64().expect("p1 next_offset") as usize;
        assert_eq!(next_off, 15);

        let p2 = hybrid_page(next_off, 15);
        assert!(p2["error"].is_null(), "{p2:#}");
        assert_eq!(p2["page"]["returned"], 15, "{p2:#}");
        assert_eq!(
            p2["page"]["total"], p1["page"]["total"],
            "total drift across pages"
        );

        let p3 = hybrid_page(30, 15);
        assert!(p3["error"].is_null(), "{p3:#}");
        assert_eq!(
            p3["page"]["total"], p1["page"]["total"],
            "total drift on page 3"
        );

        let mut paged = row_keys(&p1);
        paged.extend(row_keys(&p2));
        paged.extend(row_keys(&p3));
        assert!(
            paged.len() >= 30,
            "fixture must yield >= 30 hybrid rows across pages 1..=3, got {}",
            paged.len()
        );

        let reference = hybrid_page(0, paged.len());
        assert!(reference["error"].is_null(), "{reference:#}");
        let ref_keys = row_keys(&reference);
        assert_eq!(
            paged, ref_keys,
            "hybrid pages (limit=15) must tile the symmetric top-50 RRF pool with 0 skips and 0 rank drift"
        );
        let unique: std::collections::HashSet<&str> =
            paged.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            unique.len(),
            paged.len(),
            "hybrid pages must contain 0 duplicate items across pages"
        );
    }
}

/// kNN fix 5.4: `SemanticStrengthProfile` classifies peaked queries (`strong` / `related` /
/// `weak`), caps flat plateaus at `related`, refuses `strong` on low-score jargon queries, and
/// stays invariant across pages of the same ranked list.
#[test]
fn knn_5_4_semantic_strength_profile_classifies_peaks_plateaus_jargon_and_pages() {
    use super::super::content_candidates::{SemanticStrengthProfile, assign_semantic_strength};
    use crate::discover::MatchStrength;

    // 1. Peaked query (top1=0.24, rank10=0.05 -> rank10/top1 = 0.21 <= 0.70):
    //    strong >= 0.85 * 0.24 = 0.204, related >= 0.50 * 0.24 = 0.12.
    let peaked = vec![0.24, 0.21, 0.18, 0.14, 0.12, 0.10, 0.08, 0.07, 0.06, 0.05];
    let profile = SemanticStrengthProfile::from_ranked_scores(&peaked);
    assert!(profile.has_clear_peak());
    assert_eq!(profile.classify(0.24), MatchStrength::Strong);
    assert_eq!(profile.classify(0.21), MatchStrength::Strong);
    assert_eq!(profile.classify(0.18), MatchStrength::Related);
    assert_eq!(profile.classify(0.12), MatchStrength::Related);
    assert_eq!(profile.classify(0.10), MatchStrength::Weak);
    assert_eq!(profile.classify(0.05), MatchStrength::Weak);

    // 2. Short peaked query (< 10 hits, e.g. p08: top1=0.0549, 5 hits):
    //    rank10 defaults to 0.0, so score=0.0549 >= 0.05 is `strong`.
    let short_peak = vec![0.0549, 0.0352, 0.0334, 0.0068, 0.0033];
    let short_profile = SemanticStrengthProfile::from_ranked_scores(&short_peak);
    assert!(short_profile.has_clear_peak());
    assert_eq!(short_profile.classify(0.0549), MatchStrength::Strong);
    assert_eq!(short_profile.classify(0.0352), MatchStrength::Related);
    assert_eq!(short_profile.classify(0.0068), MatchStrength::Weak);

    // 3. Flat plateau (e.g. p05: top1=0.1329, rank10=0.1118 -> rank10/top1 = 0.84 > 0.70):
    //    no clear peak, so top rows cap at `related`, never `strong`.
    let plateau = vec![
        0.1329, 0.1295, 0.1269, 0.1269, 0.1231, 0.1191, 0.1157, 0.1157, 0.1154, 0.1118,
    ];
    let plateau_profile = SemanticStrengthProfile::from_ranked_scores(&plateau);
    assert!(!plateau_profile.has_clear_peak());
    for &score in &plateau {
        assert_eq!(plateau_profile.classify(score), MatchStrength::Related);
    }

    // 4. Low-score jargon query (e.g. j02: top1=0.0266 < 0.03 -> `weak`, never `strong`;
    //    j01: top1=0.0455 in [0.03, 0.05) -> `related`, never `strong`).
    let j02 = SemanticStrengthProfile::from_ranked_scores(&[0.0266]);
    assert_eq!(j02.classify(0.0266), MatchStrength::Weak);
    let j01 = SemanticStrengthProfile::from_ranked_scores(&[0.0455, 0.0182, 0.0068]);
    assert_eq!(j01.classify(0.0455), MatchStrength::Related);
    assert_eq!(j01.classify(0.0182), MatchStrength::Weak);

    // 5. Page invariance: assigning strength before `page_list` gives ranks 4..6 on page 2
    //    the exact same strengths as on a full `limit: 10` call.
    let make_candidates = || {
        peaked
            .iter()
            .enumerate()
            .map(|(idx, &score)| DiscoverCandidate {
                declaration_node_id: None,
                target: DiscoverTarget {
                    qualified_name: Some(format!("demo::f{idx}")),
                    file: None,
                    byte_start: None,
                    byte_end: None,
                },
                qualified_name: Some(format!("demo::f{idx}")),
                display_name: None,
                kind: None,
                item_kind: None,
                target_kind: None,
                file: None,
                line_start: None,
                line_end: None,
                span: None,
                visibility: None,
                signature: None,
                doc: None,
                module_file: None,
                semantic_facts: None,
                details: None,
                match_info: DiscoverMatch {
                    source: MatchSource::VectorItem,
                    score: Some(score),
                    raw_score: Some(score),
                    strength: None,
                    rank: idx + 1,
                    fused_from: Vec::new(),
                    score_kind: ScoreKind::Similarity,
                    source_shown: false,
                },
                preview: None,
            })
            .collect::<Vec<_>>()
    };
    let mut full = make_candidates();
    assign_semantic_strength(&mut full);
    let (_, whole10) = page_list(full, page(0, 10));

    let mut for_page2 = make_candidates();
    assign_semantic_strength(&mut for_page2);
    let (_, p2) = page_list(for_page2, page(3, 3));

    let whole_slice: Vec<Option<MatchStrength>> = whole10[3..6]
        .iter()
        .map(|c| c.match_info.strength)
        .collect();
    let p2_slice: Vec<Option<MatchStrength>> = p2.iter().map(|c| c.match_info.strength).collect();
    assert_eq!(p2_slice, whole_slice);
    assert_eq!(
        p2_slice,
        vec![
            Some(MatchStrength::Related),
            Some(MatchStrength::Related),
            Some(MatchStrength::Weak),
        ]
    );
}

/// Issue 02: `SemanticStrengthProfile::to_metadata_value` surfaces the exact query-relative bands
/// for peaked queries (including the live `apex-3` 7-hit shape), flat plateaus (omitting
/// `strong_min` when `clear_peak` is false), low-score jargon queries, and empty lists.
#[test]
fn issue_02_semantic_strength_bands_metadata_covers_peak_plateau_jargon_and_empty() {
    use super::super::content_candidates::{SemanticStrengthProfile, assign_semantic_strength};
    use crate::discover::MatchStrength;

    // 1. Live `apex-3` peaked shape (7 hits above floor, top1=0.2132 -> rank10=0.0):
    //    strong_min = max(0.05, 0.85 * 0.2132) = 0.1812, related_min = 0.1066.
    let apex_scores = [0.2132, 0.141, 0.089, 0.0592, 0.031, 0.014, 0.005];
    let apex = SemanticStrengthProfile::from_ranked_scores(&apex_scores);
    assert_eq!(apex.classify(0.2132), MatchStrength::Strong);
    assert_eq!(apex.classify(0.0592), MatchStrength::Weak);
    assert_eq!(
        apex.to_metadata_value(),
        Some(serde_json::json!({
            "scale": "query_relative_cosine",
            "top1": 0.2132,
            "rank10": 0.0,
            "clear_peak": true,
            "strong_min": 0.1812,
            "related_min": 0.1066,
        }))
    );

    // 2. Flat plateau (`rank10 / top1 > 0.70`): `clear_peak: false` and `strong_min` omitted.
    let plateau = SemanticStrengthProfile::from_ranked_scores(&[
        0.1329, 0.1295, 0.1269, 0.1269, 0.1231, 0.1191, 0.1157, 0.1157, 0.1154, 0.1118,
    ]);
    let plateau_meta = plateau.to_metadata_value().expect("plateau metadata");
    assert_eq!(
        plateau_meta,
        serde_json::json!({
            "scale": "query_relative_cosine",
            "top1": 0.1329,
            "rank10": 0.1118,
            "clear_peak": false,
            "related_min": 0.0664,
        })
    );
    assert!(plateau_meta.get("strong_min").is_none());

    // 3. Low-score jargon query (`top1 = 0.0266 < 0.03`): floor cutoffs explain `weak`.
    let jargon = SemanticStrengthProfile::from_ranked_scores(&[0.0266]);
    assert_eq!(
        jargon.to_metadata_value(),
        Some(serde_json::json!({
            "scale": "query_relative_cosine",
            "top1": 0.0266,
            "rank10": 0.0,
            "clear_peak": true,
            "strong_min": 0.05,
            "related_min": 0.03,
        }))
    );

    // 4. Empty or non-positive list omits `strength_bands`.
    let mut empty: Vec<DiscoverCandidate> = Vec::new();
    assert_eq!(assign_semantic_strength(&mut empty), None);
    assert_eq!(
        SemanticStrengthProfile::from_ranked_scores(&[]).to_metadata_value(),
        None
    );
    assert_eq!(
        SemanticStrengthProfile::from_ranked_scores(&[0.0]).to_metadata_value(),
        None
    );
}
