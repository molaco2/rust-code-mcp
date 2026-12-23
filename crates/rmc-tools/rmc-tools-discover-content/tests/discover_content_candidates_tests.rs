// rmc-boundary: legacy-cargo
use super::*;
use std::collections::HashMap;

/// What a semantic item row gives besides its name and place, in these tests: its signature,
/// read from a fresh snapshot, and its first doc line.
const ITEM_ROWS: SignatureRows = SignatureRows {
    fresh: true,
    doc: true,
};

#[test]
fn hybrid_bm25_only_fusion_reports_effective_source_bm25() {
    // Regression (improve-plan PR-2): hybrid requested while the semantic
    // leg contributes nothing — unavailable (e.g. 0/N items embedded) or
    // simply zero hits for the query, treated uniformly — must not label
    // BM25-only matches as `hybrid`. Effective source is derived purely
    // from the fused contributions; `fused_from` stays `["bm25"]`.
    let bm25 = vec![
        Ranked {
            key: 1u32,
            raw_score: 2.0,
            payload: (),
        },
        Ranked {
            key: 2u32,
            raw_score: 1.0,
            payload: (),
        },
    ];
    let semantic: Vec<Ranked<u32, ()>> = Vec::new();
    let fused = rrf_fuse(bm25, semantic, 60.0, 1.0, 1.0, |_, _| ());
    assert_eq!(fused.len(), 2);
    for hit in &fused {
        let (source, fused_from) = hybrid_match_provenance(hit.rank_a, hit.rank_b);
        assert_eq!(
            source,
            MatchSource::Bm25,
            "BM25-only fusion must not report hybrid"
        );
        assert_eq!(fused_from, vec![MatchSource::Bm25]);
    }
}

/// Step 11 (output-7): a hybrid row gives the fused score one time (`match.score`). Its details
/// give only the leg ranks and scores, and only for the legs that found the row: no null field,
/// no fused copy, and no echo of the mode or the effective source.
#[test]
fn hybrid_details_give_only_the_legs_that_found_the_row() {
    let bm25 = vec![Ranked {
        key: 1u32,
        raw_score: 32.651_64,
        payload: (),
    }];
    let semantic = vec![
        Ranked {
            key: 1u32,
            raw_score: 0.749_974_7,
            payload: (),
        },
        Ranked {
            key: 2u32,
            raw_score: 0.5,
            payload: (),
        },
    ];
    let fused = rrf_fuse(bm25, semantic, 60.0, 1.0, 1.0, |_, _| ());
    let both = fused.iter().find(|hit| hit.key == 1).expect("both legs");
    assert_eq!(
        hybrid_leg_details(both),
        serde_json::json!({
            "bm25_rank": 1,
            "bm25_score": 32.6516,
            "semantic_rank": 1,
            "semantic_score": 0.75,
        })
    );
    let semantic_only = fused.iter().find(|hit| hit.key == 2).expect("one leg");
    assert_eq!(
        hybrid_leg_details(semantic_only),
        serde_json::json!({"semantic_rank": 2, "semantic_score": 0.5})
    );
}

#[test]
fn hybrid_provenance_reports_hybrid_only_for_two_leg_fusion() {
    let bm25 = vec![
        Ranked {
            key: 1u32,
            raw_score: 2.0,
            payload: (),
        },
        Ranked {
            key: 2u32,
            raw_score: 1.0,
            payload: (),
        },
    ];
    let semantic = vec![
        Ranked {
            key: 1u32,
            raw_score: 0.9,
            payload: (),
        },
        Ranked {
            key: 3u32,
            raw_score: 0.5,
            payload: (),
        },
    ];
    let fused = rrf_fuse(bm25, semantic, 60.0, 1.0, 1.0, |_, _| ());
    let by_key: HashMap<u32, (MatchSource, Vec<MatchSource>)> = fused
        .iter()
        .map(|hit| (hit.key, hybrid_match_provenance(hit.rank_a, hit.rank_b)))
        .collect();
    assert_eq!(
        by_key[&1],
        (
            MatchSource::Hybrid,
            vec![MatchSource::Bm25, MatchSource::VectorItem]
        )
    );
    assert_eq!(by_key[&2], (MatchSource::Bm25, vec![MatchSource::Bm25]));
    assert_eq!(
        by_key[&3],
        (MatchSource::VectorItem, vec![MatchSource::VectorItem])
    );
}

/// L-08 / M-074: synthetic hybrid top-20 source-mix characterization.
/// Locks `rrf_fuse` + `hybrid_match_provenance` counting rules used in PR-39;
/// not a monorepo ranking claim (live mix still needs a monorepo probe).
#[test]
fn hybrid_synthetic_top20_source_mix_counts() {
    // BM25 keys 1..=13, semantic keys 8..=20 → union 20; overlap 8..=13.
    let bm25: Vec<Ranked<u32, ()>> = (1u32..=13)
        .map(|key| Ranked {
            key,
            raw_score: 20.0 - key as f32,
            payload: (),
        })
        .collect();
    let semantic: Vec<Ranked<u32, ()>> = (8u32..=20)
        .map(|key| Ranked {
            key,
            raw_score: 1.0 / key as f32,
            payload: (),
        })
        .collect();
    let fused = rrf_fuse(bm25, semantic, 60.0, 1.0, 1.0, |_, _| ());
    assert_eq!(fused.len(), 20, "fixture legs must fuse to a 20-hit union");

    let mut hybrid = 0usize;
    let mut bm25_only = 0usize;
    let mut vector_only = 0usize;
    for hit in &fused {
        let (source, fused_from) = hybrid_match_provenance(hit.rank_a, hit.rank_b);
        match source {
            MatchSource::Hybrid => {
                hybrid += 1;
                assert_eq!(fused_from, vec![MatchSource::Bm25, MatchSource::VectorItem]);
            }
            MatchSource::Bm25 => {
                bm25_only += 1;
                assert_eq!(fused_from, vec![MatchSource::Bm25]);
            }
            MatchSource::VectorItem => {
                vector_only += 1;
                assert_eq!(fused_from, vec![MatchSource::VectorItem]);
            }
            other => panic!("unexpected effective source {other:?}"),
        }
    }
    // Overlap 8..=13 → 6 hybrid; BM25-only 1..=7 → 7; semantic-only 14..=20 → 7.
    assert_eq!(
        (hybrid, bm25_only, vector_only),
        (6, 7, 7),
        "synthetic top-20 mix must stay deterministic for PR-39 characterization"
    );
}

#[test]
fn content_candidate_dedup_prefers_first_item_and_exact_chunk_identity() {
    let node = Node {
        id: NodeId::from_raw_bytes([7; 32]),
        kind: NodeKind::Item,
        display_name: "target".to_string(),
        qualified_name: "crate_a::target".to_string(),
        crate_id: None,
        parent_id: None,
        item_kind: Some(ItemKind::Function),
        file: Some("src/lib.rs".to_string()),
        span: Some((0, 20)),
        module_source_file: None,
        module_child_dir: None,
        visibility: None,
        attributes: Vec::new(),
        crate_target_kind: None,
    };
    let item = candidate_from_node(&node, MatchSource::Bm25, ScoreKind::Relevance, 1);
    let mut duplicate = item.clone();
    duplicate.match_info.source = MatchSource::VectorItem;
    let rows = deduplicate_content_candidates(vec![item, duplicate]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].match_info.source, MatchSource::Bm25);
}

// --- The role filter (`.plans/test-role-filter.md`, steps 4 and 5) ---------------------------

mod roles {
    use super::super::{
        ContentRoles, ContentRow, FallbackRoles, content_candidates, map_content_rows,
    };
    use super::ITEM_ROWS;
    use crate::discover::{DiscoverCandidate, MatchSource};
    use crate::params::{ByContentFilters, ByContentKind, ByContentParams};
    use rmc_graph_model::NodeId;
    use rmc_graph_similarity::{CodeRole, ExcludedByRole, NodeHit, RoleFilter, RoleMap};
    use rmc_tools_common::source_roots::WorkspacePackages;
    use rmc_tools_test_support::role_fixture::{
        APP_LIB, EXAMPLE_BENCH_ITEMS, ORPHAN, PRODUCTION_ITEMS, RoleFixture, TEST_ITEMS,
        TEST_SUPPORT_ITEMS, line_of, names,
    };

    fn packages(root: &std::path::Path) -> WorkspacePackages {
        let ws = rmc_workspace_fs::WorkspaceRoot::open(root).unwrap();
        WorkspacePackages::discover(&ws.handle())
    }

    fn params(
        kind: ByContentKind,
        include_tests: Option<bool>,
        test: Option<bool>,
    ) -> ByContentParams {
        ByContentParams {
            query: "LIMIT".to_string(),
            kind,
            scope: None,
            embedding_profile: None,
            filters: ByContentFilters {
                test,
                ..Default::default()
            },
            include_tests,
            include_examples: None,
        }
    }

    fn chunk_row(file: &str, lines: (u32, u32), symbol: &str, score: f32) -> super::super::Bm25Row {
        let chunk: rmc_engine_search::CodeChunk = serde_json::from_value(serde_json::json!({
            "id": rmc_engine_search::ChunkId::new(),
            "content": format!("{symbol} chunk"),
            "context": {
                "file_path": file,
                "module_path": [],
                "symbol_name": symbol,
                "symbol_kind": "function",
                "imports": [],
                "outgoing_calls": [],
                "line_start": lines.0,
                "line_end": lines.1,
            },
        }))
        .expect("chunk json");
        (chunk.id, score, chunk)
    }

    /// Every callable or type-shaped item node (every compilation copy), with its name, file and
    /// line range.
    fn item_rows(
        snap: &rmc_graph_store::OpenedSnapshot,
    ) -> Vec<(NodeId, String, String, (u32, u32))> {
        let rtxn = snap.read_txn().unwrap();
        let mut rows: Vec<_> = rtxn
            .nodes()
            .unwrap()
            .map(Result::unwrap)
            .filter(|(_, node)| {
                node.kind == rmc_graph_model::NodeKind::Item
                    && node.file.is_some()
                    && node.span.is_some()
                    && node
                        .item_kind
                        .is_some_and(|kind| kind.is_callable() || kind.is_type())
            })
            .map(|(id, node)| {
                let file = node.file.clone().unwrap();
                let lines = crate::similarity::line_range_for_span(snap, &file, node.span.unwrap());
                (id, node.qualified_name, file, lines)
            })
            .collect();
        rows.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        rows
    }

    /// The item of each candidate: its qualified name, or for a row with no item the symbol name
    /// of its chunk. BM25 line resolution maps a chunk to the smallest item that contains the
    /// whole lines, with their indentation, so an indented item (`mod tests { fn helper }`, a
    /// method) is a row with no item; it still gets the role of its lines.
    fn candidate_names(candidates: &[DiscoverCandidate]) -> Vec<String> {
        let mut names: Vec<String> = candidates
            .iter()
            .filter_map(|candidate| {
                candidate
                    .qualified_name
                    .clone()
                    .or_else(|| candidate.display_name.clone())
            })
            .collect();
        names.sort();
        names
    }

    fn role_of(candidate: &DiscoverCandidate) -> String {
        candidate.details.as_ref().unwrap()["role"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// `filters.test` is the old test filter: `false` is `include_tests=false`, `true` keeps only
    /// test and test-support code (and unknown code). It applies only when `include_tests` is
    /// absent, and each use names the new parameter.
    #[test]
    fn the_old_test_filter_is_an_alias_with_a_diagnostic() {
        let (selection, diagnostic) =
            ContentRoles::from_params(&params(ByContentKind::Text, None, None));
        assert_eq!(selection.filter, RoleFilter::PRODUCTION);
        assert!(!selection.tests_only && diagnostic.is_none());

        let (selection, diagnostic) =
            ContentRoles::from_params(&params(ByContentKind::Text, None, Some(false)));
        assert_eq!(selection.filter, RoleFilter::PRODUCTION);
        assert!(diagnostic.unwrap().contains("include_tests"));

        let (selection, diagnostic) =
            ContentRoles::from_params(&params(ByContentKind::Text, None, Some(true)));
        assert!(selection.filter.include_tests && selection.tests_only);
        assert!(
            diagnostic
                .unwrap()
                .contains("only test and test-support code")
        );
        assert!(selection.admits(CodeRole::Test) && selection.admits(CodeRole::TestSupport));
        assert!(
            selection.admits(CodeRole::Unknown),
            "unknown code always stays"
        );
        assert!(!selection.admits(CodeRole::Production));

        let (selection, diagnostic) =
            ContentRoles::from_params(&params(ByContentKind::Text, Some(false), Some(true)));
        assert_eq!(selection.filter, RoleFilter::PRODUCTION);
        assert!(!selection.tests_only);
        assert!(diagnostic.unwrap().contains("ignored"));
    }

    /// One BM25 row for each line range of each item copy: `by_content` keeps exactly the plan's
    /// role lists for each flag combination, one candidate for each item, with its role. `search`
    /// and the KNN tools (`get_similar_code`, `similar_to`, `cluster`) keep the same lists
    /// (`rmc-tools-query` and `rmc-graph-similarity-retrieval` role tests).
    #[test]
    fn by_content_keeps_the_roles_that_the_flags_admit() {
        let fixture = RoleFixture::new("content-roles-eligible");
        let snap = &fixture.snapshot;
        let roles = RoleMap::for_snapshot(snap).unwrap();
        let rows: Vec<_> = item_rows(snap)
            .into_iter()
            .map(|(_, name, file, lines)| chunk_row(&file, lines, &name, 1.0))
            .collect();
        let pkgs = packages(fixture.root());
        let run = |include_tests: bool, include_examples: bool| {
            let mut request = params(ByContentKind::Text, Some(include_tests), None);
            request.include_examples = Some(include_examples);
            let (selection, _) = ContentRoles::from_params(&request);
            let mut diagnostics = Vec::new();
            content_candidates(
                fixture.root(),
                Some(snap),
                Some(&roles),
                FallbackRoles::NONE,
                &pkgs,
                selection,
                &request,
                rows.clone(),
                Vec::new(),
                ITEM_ROWS,
                &mut diagnostics,
            )
            .expect("content candidates")
        };
        let default = run(false, false);
        assert_eq!(
            candidate_names(&default.candidates),
            names(&[PRODUCTION_ITEMS])
        );
        assert!(
            default
                .candidates
                .iter()
                .filter(|candidate| candidate.qualified_name.as_deref() == Some("app::prod"))
                .count()
                == 1,
            "one candidate for the item"
        );
        let with_tests = run(true, false);
        assert_eq!(
            candidate_names(&with_tests.candidates),
            names(&[PRODUCTION_ITEMS, TEST_ITEMS, TEST_SUPPORT_ITEMS])
        );
        let t = with_tests
            .candidates
            .iter()
            .find(|candidate| candidate.qualified_name.as_deref() == Some("app::t"))
            .unwrap();
        assert_eq!(role_of(t), "test");
        let all = run(true, true);
        assert_eq!(
            candidate_names(&all.candidates),
            names(&[
                PRODUCTION_ITEMS,
                TEST_ITEMS,
                TEST_SUPPORT_ITEMS,
                EXAMPLE_BENCH_ITEMS
            ])
        );
    }

    /// Rows with no item: a chunk on a `const` gets the role of its lines (production code, or
    /// `mod tests`), and a chunk of a file that no compilation contains is `Unknown` and stays.
    /// The removed rows are counted apart from the items of the scope.
    #[test]
    fn rows_with_no_item_get_the_role_of_their_lines() {
        let fixture = RoleFixture::new("content-roles-rows");
        let snap = &fixture.snapshot;
        let roles = RoleMap::for_snapshot(snap).unwrap();
        let prod = line_of(APP_LIB, "PROD_LIMIT");
        let test = line_of(APP_LIB, "TEST_LIMIT");
        let orphan = line_of(ORPHAN, "ORPHAN_LIMIT");
        let rows = vec![
            chunk_row("app/src/lib.rs", (prod, prod), "PROD_LIMIT", 3.0),
            chunk_row("app/src/lib.rs", (test, test), "TEST_LIMIT", 2.0),
            chunk_row("app/src/orphan.rs", (orphan, orphan), "ORPHAN_LIMIT", 1.0),
        ];
        let pkgs = packages(fixture.root());
        assert_eq!(
            map_content_rows(
                Some(snap),
                Some(&roles),
                FallbackRoles::NONE,
                fixture.root(),
                &rows
            ),
            vec![
                ContentRow::Chunk {
                    role: Some(CodeRole::Production)
                },
                ContentRow::Chunk {
                    role: Some(CodeRole::Test)
                },
                ContentRow::Chunk {
                    role: Some(CodeRole::Unknown)
                },
            ]
        );
        let request = params(ByContentKind::Text, None, None);
        let (selection, _) = ContentRoles::from_params(&request);
        let mut diagnostics = Vec::new();
        let out = content_candidates(
            fixture.root(),
            Some(snap),
            Some(&roles),
            FallbackRoles::NONE,
            &pkgs,
            selection,
            &request,
            rows,
            Vec::new(),
            ITEM_ROWS,
            &mut diagnostics,
        )
        .unwrap();
        let roles_of_rows: Vec<String> = out.candidates.iter().map(role_of).collect();
        assert_eq!(roles_of_rows, vec!["production", "unknown"]);
        assert_eq!(
            out.removed_rows,
            ExcludedByRole {
                test: 1,
                test_support: 0,
                example_bench: 0
            }
        );
    }

    /// Hybrid: the BM25 hit of one copy of `app::prod` and the KNN hit of the other copy fuse
    /// into one candidate. Two items with the same simple name (`demo::main`, `b::main`) stay two.
    #[test]
    fn hybrid_fuses_the_copies_of_one_item_and_keeps_different_owners() {
        let fixture = RoleFixture::new("content-roles-hybrid");
        let snap = &fixture.snapshot;
        let roles = RoleMap::for_snapshot(snap).unwrap();
        let items = item_rows(snap);
        let copies = |name: &str| -> Vec<(NodeId, String, (u32, u32))> {
            items
                .iter()
                .filter(|(_, qualified, _, _)| qualified == name)
                .map(|(id, _, file, lines)| (*id, file.clone(), *lines))
                .collect()
        };
        let prod = copies("app::prod");
        let representative = roles.representative(prod[0].0);
        let (file, lines) = (prod[0].1.clone(), prod[0].2);
        let other = prod
            .iter()
            .map(|(id, _, _)| *id)
            .find(|id| *id != representative)
            .expect("a second copy");
        let mut request = params(ByContentKind::Hybrid, None, None);
        request.include_examples = Some(true);
        let (selection, _) = ContentRoles::from_params(&request);
        let mut rows = vec![chunk_row(&file, lines, "app::prod", 2.0)];
        for name in ["demo::main", "b::main"] {
            let (_, file, lines) = copies(name)[0].clone();
            rows.push(chunk_row(&file, lines, name, 1.0));
        }
        let knn = vec![NodeHit {
            node_id: other,
            qualified_name: "app::prod".to_string(),
            item_kind: None,
            file: file.clone(),
            span: (0, 0),
            score: 0.9,
            role: CodeRole::Production,
        }];
        let pkgs = packages(fixture.root());
        let mut diagnostics = Vec::new();
        let out = content_candidates(
            fixture.root(),
            Some(snap),
            Some(&roles),
            FallbackRoles::NONE,
            &pkgs,
            selection,
            &request,
            rows,
            knn,
            ITEM_ROWS,
            &mut diagnostics,
        )
        .unwrap();
        let prod_rows: Vec<&DiscoverCandidate> = out
            .candidates
            .iter()
            .filter(|candidate| candidate.qualified_name.as_deref() == Some("app::prod"))
            .collect();
        assert_eq!(prod_rows.len(), 1, "{:?}", candidate_names(&out.candidates));
        // Step 11 (output-7): the effective source is `match.source` only; the details give the
        // leg values and do not repeat it.
        assert_eq!(prod_rows[0].match_info.source, MatchSource::Hybrid);
        assert!(
            prod_rows[0]
                .details
                .as_ref()
                .unwrap()
                .get("effective_source")
                .is_none(),
            "{:?}",
            prod_rows[0].details
        );
        assert_eq!(
            candidate_names(&out.candidates),
            vec!["app::prod", "b::main", "demo::main"]
        );
    }

    /// G10: hybrid keeps every BM25 row at its text rank. A const (an item that only
    /// `resolve_hit_to_item` reaches) and a keyword-only chunk fuse in the BM25 order instead of
    /// trailing the fused list; the const keeps its role and fuses with its KNN hit, and the
    /// keyword row keeps `resolved: false` next to its leg details.
    #[test]
    fn hybrid_keeps_keyword_rows_at_their_text_rank() {
        let fixture = RoleFixture::new("content-roles-hybrid-keyword");
        let snap = &fixture.snapshot;
        let roles = RoleMap::for_snapshot(snap).unwrap();
        let (prod_limit, orphan) = (
            line_of(APP_LIB, "PROD_LIMIT"),
            line_of(ORPHAN, "ORPHAN_LIMIT"),
        );
        let (_, _, file, lines) = item_rows(snap)
            .into_iter()
            .find(|(_, name, _, _)| name == "app::prod")
            .expect("app::prod");
        let rows = vec![
            chunk_row(
                "app/src/lib.rs",
                (prod_limit, prod_limit),
                "PROD_LIMIT",
                3.0,
            ),
            chunk_row(&file, lines, "app::prod", 2.0),
            chunk_row("app/src/orphan.rs", (orphan, orphan), "ORPHAN_LIMIT", 1.0),
        ];
        let const_hit = rmc_graph_codemap::SeedHit {
            file_path: "app/src/lib.rs".into(),
            line_start: prod_limit,
            line_end: prod_limit,
            score: 3.0,
        };
        let const_id = rmc_graph_codemap::resolve_hit_to_item(snap, &const_hit)
            .unwrap()
            .expect("PROD_LIMIT is an item");
        let pkgs = packages(fixture.root());
        let run = |kind: ByContentKind, knn: Vec<NodeHit>| {
            let request = params(kind, None, None);
            let (selection, _) = ContentRoles::from_params(&request);
            let out = content_candidates(
                fixture.root(),
                Some(snap),
                Some(&roles),
                FallbackRoles::NONE,
                &pkgs,
                selection,
                &request,
                rows.clone(),
                knn,
                ITEM_ROWS,
                &mut Vec::new(),
            );
            out.expect("content candidates").candidates
        };
        let order = |candidates: &[DiscoverCandidate]| -> Vec<Option<String>> {
            candidates
                .iter()
                .map(|c| c.qualified_name.clone())
                .collect()
        };
        let text = run(ByContentKind::Text, Vec::new());
        let hybrid = run(ByContentKind::Hybrid, Vec::new());
        assert_eq!(
            order(&hybrid),
            order(&text),
            "an empty semantic leg gives the text order"
        );
        assert_eq!(hybrid.len(), 3, "{:?}", order(&hybrid));
        assert_eq!(hybrid[0].details.as_ref().unwrap()["bm25_rank"], 1);
        assert_eq!(role_of(&hybrid[0]), "production");
        let keyword = hybrid[2].details.as_ref().unwrap();
        assert_eq!(
            (&keyword["resolved"], &keyword["bm25_rank"]),
            (&false.into(), &3.into())
        );

        let knn = vec![NodeHit {
            node_id: const_id,
            qualified_name: "app::PROD_LIMIT".to_string(),
            item_kind: None,
            file: "app/src/lib.rs".to_string(),
            span: (0, 0),
            score: 0.9,
            role: CodeRole::Production,
        }];
        let fused = run(ByContentKind::Hybrid, knn);
        assert_eq!(
            fused[0].match_info.fused_from,
            vec![MatchSource::Bm25, MatchSource::VectorItem],
            "{:?}",
            order(&fused)
        );
        assert_eq!(role_of(&fused[0]), "production");
    }

    /// Exact literal: a match in an item gets the item's role, and a match on a line with no item
    /// gets the role of its line. The defaults keep production and unknown code only.
    ///
    /// Changed on purpose in on-point slice 5b (defect `03 I-8`): a match on a `const` line names
    /// the const, so the hidden test match is a hidden item, no longer a removed row with no item.
    #[tokio::test]
    async fn exact_literal_rows_follow_the_role_filter() {
        let fixture = RoleFixture::new("content-roles-literal");
        let snap = &fixture.snapshot;
        let roles = RoleMap::for_snapshot(snap).unwrap();
        let run = |include_tests: Option<bool>| {
            let mut request = params(ByContentKind::ExactLiteral, include_tests, None);
            request.query = "_LIMIT: u32".to_string();
            request
        };
        let request = run(None);
        let (selection, _) = ContentRoles::from_params(&request);
        let mut diagnostics = Vec::new();
        let out = crate::content_search::exact_literal_candidates(
            fixture.root(),
            Some(snap),
            Some(&roles),
            FallbackRoles::NONE,
            selection,
            &request,
            &mut diagnostics,
        )
        .await
        .unwrap();
        let rows: Vec<(Option<String>, String)> = out
            .candidates
            .iter()
            .map(|candidate| (candidate.file.clone(), role_of(candidate)))
            .collect();
        assert_eq!(
            rows,
            vec![
                (Some("app/src/lib.rs".to_string()), "production".to_string()),
                (Some("app/src/orphan.rs".to_string()), "unknown".to_string()),
            ]
        );
        assert_eq!(out.removed_rows.test, 0);
        assert_eq!(out.hidden_hits.into_counts().get("test"), Some(&1));

        let request = run(Some(true));
        let (selection, _) = ContentRoles::from_params(&request);
        let out = crate::content_search::exact_literal_candidates(
            fixture.root(),
            Some(snap),
            Some(&roles),
            FallbackRoles::NONE,
            selection,
            &request,
            &mut diagnostics,
        )
        .await
        .unwrap();
        assert_eq!(out.candidates.len(), 3);
        assert!(out.removed_rows.is_empty());
    }

    // --- A filtered BM25 window (`.plans/output-7-fixes.md`, step 2) ------------------------

    /// The window of a filtered request counts only the rows that the content filters keep, as
    /// the final filter does: it grows past rows that the filters remove, and it stops when the
    /// page is full, before every match is read.
    #[test]
    fn the_filtered_window_grows_until_the_filters_fill_the_page() {
        use super::super::{eligible_content_rows, eligible_filtered_content_rows};
        use rmc_graph_similarity::{BM25_WINDOW_MAX, adaptive_window};

        let fixture = RoleFixture::new("content-filtered-window");
        let snap = &fixture.snapshot;
        let roles = RoleMap::for_snapshot(snap).unwrap();
        let all: Vec<_> = item_rows(snap)
            .into_iter()
            .map(|(_, name, file, lines)| chunk_row(&file, lines, &name, 1.0))
            .collect();
        let (shared, app): (Vec<_>, Vec<_>) = all
            .into_iter()
            .partition(|(_, _, chunk)| chunk.context.file_path.starts_with("shared"));
        assert!(!shared.is_empty(), "the copies of `shared::shared_fn`");
        // The `app` rows first, then the `shared` rows, then the `app` rows again.
        let rows: Vec<_> = app.iter().chain(&shared).chain(&app).cloned().collect();
        let mut request = params(ByContentKind::Text, None, None);
        let pkgs = packages(fixture.root());
        let (selection, _) = ContentRoles::from_params(&request);
        let count = |request: &ByContentParams, rows: &[super::super::Bm25Row]| {
            eligible_filtered_content_rows(
                Some(snap),
                fixture.root(),
                rows,
                &map_content_rows(
                    Some(snap),
                    Some(&roles),
                    FallbackRoles::NONE,
                    fixture.root(),
                    rows,
                ),
                selection,
                request,
            )
        };
        // With no content filter, the count is the role-filter count.
        assert_eq!(
            count(&request, &rows),
            eligible_content_rows(
                &map_content_rows(
                    Some(snap),
                    Some(&roles),
                    FallbackRoles::NONE,
                    fixture.root(),
                    &rows
                ),
                selection
            )
        );

        // With a path filter, the count agrees with the candidates that the final filter keeps.
        request.filters.path_contains = Some("shared/".to_string());
        let out = content_candidates(
            fixture.root(),
            Some(snap),
            Some(&roles),
            FallbackRoles::NONE,
            &pkgs,
            selection,
            &request,
            rows.clone(),
            Vec::new(),
            ITEM_ROWS,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(candidate_names(&out.candidates), vec!["shared::shared_fn"]);
        assert_eq!(count(&request, &rows), 1);

        // The window grows past the `app` rows, and stops at the page before the end.
        let fetch = |window: usize| {
            Ok::<_, std::convert::Infallible>(rows.iter().take(window).cloned().collect::<Vec<_>>())
        };
        let (read, over_fetch, _) =
            adaptive_window(1, BM25_WINDOW_MAX, fetch, |window| count(&request, window));
        assert!(over_fetch.window > 3, "{over_fetch:?}");
        assert!(
            !over_fetch.exhausted && !over_fetch.stopped_at_max,
            "{over_fetch:?}"
        );
        assert_eq!(count(&request, &read), 1);
    }

    /// A bound that stops the window before the filters fill the page gives `incomplete`, not
    /// `empty`, with a `partial_coverage` diagnostic that names the bound. A read of every match
    /// keeps `empty`.
    #[test]
    fn a_bound_that_stops_the_window_first_gives_incomplete() {
        use super::super::eligible_filtered_content_rows;
        use crate::content_search::{SemanticLegRead, bounded_read_can_miss_rows};
        use crate::discover::DiscoverDiagnostic;
        use crate::discover::response::{compute_response_facts, response_with_candidates};
        use rmc_graph_similarity::adaptive_window;
        use rmc_tools_common::wire_shape::StatusFacts;

        let fixture = RoleFixture::new("content-bounded-window");
        let snap = &fixture.snapshot;
        let roles = RoleMap::for_snapshot(snap).unwrap();
        let rows: Vec<_> = item_rows(snap)
            .into_iter()
            .map(|(_, name, file, lines)| chunk_row(&file, lines, &name, 1.0))
            .collect();
        let mut request = params(ByContentKind::Text, None, None);
        request.filters.path_contains = Some("no-such-dir/".to_string());
        let (selection, _) = ContentRoles::from_params(&request);
        let fetch = |window: usize| {
            Ok::<_, std::convert::Infallible>(rows.iter().take(window).cloned().collect::<Vec<_>>())
        };
        let count = |window: &[super::super::Bm25Row]| {
            eligible_filtered_content_rows(
                Some(snap),
                fixture.root(),
                window,
                &map_content_rows(
                    Some(snap),
                    Some(&roles),
                    FallbackRoles::NONE,
                    fixture.root(),
                    window,
                ),
                selection,
                &request,
            )
        };
        let status = |reason: Option<String>| {
            let diagnostics = reason
                .map(|reason| DiscoverDiagnostic::PartialCoverage {
                    mode: "by_content".to_string(),
                    reason,
                })
                .into_iter()
                .collect();
            let meta = crate::response::ListMeta {
                total_match_count: 0,
                offset: 0,
                limit: 1,
                summary: false,
                returned_match_count: 0,
                ..Default::default()
            };
            compute_response_facts(&response_with_candidates(
                "by_content",
                "/workspace",
                None,
                meta,
                Vec::new(),
                diagnostics,
            ))
        };

        let capped_semantic = SemanticLegRead {
            cap: crate::discover::CONTENT_FETCH,
            read: crate::discover::CONTENT_FETCH,
            below_floor: 0,
            capped: true,
            grows: true,
        };
        let uncapped_semantic = SemanticLegRead {
            cap: crate::discover::CONTENT_FETCH,
            read: 12,
            below_floor: 0,
            capped: false,
            grows: true,
        };

        // The bound (3 rows) stops the window first: the miss is not proved.
        let (_, bounded, _) = adaptive_window(1, 3, fetch, count);
        assert!(bounded.stopped_at_max && !bounded.exhausted, "{bounded:?}");
        let reason = bounded_read_can_miss_rows(Some(bounded), None, 0, 1).expect("can miss rows");
        assert!(reason.contains("maximum of 3 chunks"), "{reason}");
        assert_eq!(
            status(Some(reason)),
            StatusFacts {
                answered: false,
                complete: true,
                exhaustive: false,
            }
        );

        // The window reads every row: the miss is a proof of absence.
        let (_, exhausted, _) = adaptive_window(1, 1_000, fetch, count);
        assert!(exhausted.exhausted, "{exhausted:?}");
        let reason = bounded_read_can_miss_rows(Some(exhausted), None, 0, 1);
        assert_eq!(reason, None);
        assert_eq!(status(reason), StatusFacts::of_word("empty"));

        // A full page needs no proof; a full semantic read with a short page can miss rows.
        assert_eq!(
            bounded_read_can_miss_rows(Some(bounded), Some(capped_semantic), 1, 1),
            None
        );
        let semantic = bounded_read_can_miss_rows(None, Some(capped_semantic), 0, 1)
            .expect("semantic read is bounded");
        assert!(semantic.contains("semantic leg"), "{semantic}");
        assert_eq!(
            bounded_read_can_miss_rows(None, Some(uncapped_semantic), 0, 1),
            None
        );
    }
}

/// Step 18 (output-7): `rrf_fuse` ranks each leg by its input order. The hybrid BM25 leg came
/// from a `HashMap`, so its ranks did not follow the BM25 scores (in the output-7 response, rank
/// 2 had 25.8 and rank 14 had 39.8). The leg is now in BM25 order (the text list's positions,
/// best first), and a repeated semantic representative is dropped, so it does not move the
/// ranks after it.
#[test]
fn hybrid_legs_are_ranked_by_score_before_the_fusion() {
    let node = |n: u8| NodeId::from_raw_bytes([n; 32]);
    let bm25: HashMap<NodeId, f32> = (1..=40u8).map(|n| (node(n), f32::from(n))).collect();
    let positions: HashMap<NodeId, usize> =
        (1..=40u8).map(|n| (node(n), usize::from(40 - n))).collect();
    let hit = |n: u8, score: f32| NodeHit {
        node_id: node(n),
        qualified_name: format!("app::f{n}"),
        item_kind: None,
        file: "src/lib.rs".to_string(),
        span: (0, 0),
        score,
        role: CodeRole::Production,
    };
    let semantic = vec![hit(41, 0.9), hit(39, 0.8), hit(41, 0.7), hit(1, 0.6)];

    let (bm25_ranked, semantic_ranked) = hybrid_leg_rankings(&bm25, &positions, &[], &semantic);
    let item = |n: u8| HybridKey::Item(node(n));
    let bm25_keys: Vec<HybridKey> = bm25_ranked.iter().map(|row| row.key).collect();
    let by_score: Vec<HybridKey> = (1..=40u8).rev().map(item).collect();
    assert_eq!(
        bm25_keys, by_score,
        "the BM25 leg must be in score order, best first"
    );
    let semantic_keys: Vec<HybridKey> = semantic_ranked.iter().map(|row| row.key).collect();
    assert_eq!(semantic_keys, vec![item(41), item(39), item(1)]);

    let fused = rrf_fuse(bm25_ranked, semantic_ranked, 60.0, 1.0, 1.0, |_, _| ());
    let order: Vec<(HybridKey, Option<usize>, Option<usize>)> = fused
        .iter()
        .take(4)
        .map(|hit| (hit.key, hit.rank_a, hit.rank_b))
        .collect();
    // 39: 1/62 + 1/62; 1: 1/100 + 1/63; 40: 1/61 (BM25 only); 41: 1/61 (semantic only).
    assert_eq!(
        order,
        vec![
            (item(39), Some(2), Some(2)),
            (item(1), Some(40), Some(3)),
            (item(40), Some(1), None),
            (item(41), None, Some(1)),
        ]
    );
}

/// G11: a failed BM25 read is never an empty, fully read list. The window keeps the rows that
/// it read before the failure, says it did not read every match, and returns the error.
#[test]
fn adaptive_window_keeps_earlier_rows_when_a_later_window_fails() {
    use rmc_graph_similarity::adaptive_window;
    let rows: Vec<u32> = (0..100).collect();
    let fails_past_three = |window: usize| {
        if window > 3 {
            Err("reader closed")
        } else {
            Ok(rows.iter().take(window).copied().collect::<Vec<_>>())
        }
    };
    let (read, over_fetch, failure) = adaptive_window(1, 1_000, fails_past_three, |_| 0);
    assert_eq!(
        read,
        vec![0, 1, 2],
        "the rows of the window read before the failure"
    );
    assert_eq!((over_fetch.window, over_fetch.exhausted), (3, false));
    assert_eq!(failure, Some("reader closed"));

    let always_fails = |_: usize| Err::<Vec<u32>, _>("index gone");
    let (read, over_fetch, failure) = adaptive_window(1, 1_000, always_fails, |_| 0);
    assert!(read.is_empty() && !over_fetch.exhausted, "{over_fetch:?}");
    assert_eq!(failure, Some("index gone"));
}

/// kNN fix 6.2: with no snapshot (or an unmatched chunk from a changed/new file), BM25 fallback
/// rows emit the envelope-v2 shape (`qualified_name`, `item_kind` or `node_kind`, one-line
/// `signature`, optional one-line `doc` unless `summary: true`, `line_start`/`line_end`,
/// `details.resolved: false`) with no multi-line `preview` and no raw `details.symbol_kind`.
#[test]
fn knn_6_2_unmatched_and_no_snapshot_bm25_chunks_emit_v2_rows_without_multiline_preview() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("crates/demo-pkg/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/demo-pkg\"]\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crates/demo-pkg/Cargo.toml"),
        "[package]\nname = \"demo-pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    let src = "/// Compute the widget score.\n/// Extra line.\npub fn compute_score(x: u32) -> u32 {\n    x + 1\n}\n\npub mod sub {\n    pub type Alias = u32;\n}\n";
    std::fs::write(root.join("crates/demo-pkg/src/scorer.rs"), src).unwrap();

    let ws = rmc_workspace_fs::WorkspaceRoot::open(root).unwrap();
    let packages = WorkspacePackages::discover(&ws.handle());

    let make_chunk = |symbol: &str,
                      kind: &str,
                      lines: (usize, usize),
                      content: &str,
                      doc: Option<&str>|
     -> Bm25Row {
        let chunk: rmc_engine_search::CodeChunk = serde_json::from_value(serde_json::json!({
            "id": rmc_engine_search::ChunkId::new(),
            "content": content,
            "context": {
                "file_path": "crates/demo-pkg/src/scorer.rs",
                "module_path": ["crate", "scorer"],
                "symbol_name": symbol,
                "symbol_kind": kind,
                "docstring": doc,
                "imports": [],
                "outgoing_calls": [],
                "line_start": lines.0,
                "line_end": lines.1,
            },
        }))
        .unwrap();
        (chunk.id, 12.5, chunk)
    };

    let rows = vec![
        make_chunk(
            "compute_score",
            "function",
            (1, 5),
            "/// Compute the widget score.\n/// Extra line.\npub fn compute_score(x: u32) -> u32 {\n    x + 1\n}",
            Some("/// Compute the widget score.\n/// Extra line."),
        ),
        make_chunk(
            "sub",
            "module",
            (7, 9),
            "pub mod sub {\n    pub type Alias = u32;\n}",
            None,
        ),
        make_chunk("Alias", "type", (8, 8), "pub type Alias = u32;", None),
    ];

    let request = ByContentParams {
        query: "compute_score".to_string(),
        kind: ByContentKind::Text,
        scope: None,
        embedding_profile: None,
        filters: Default::default(),
        include_tests: None,
        include_examples: None,
    };
    let (selection, _) = ContentRoles::from_params(&request);
    let fallback = FallbackRoles {
        packages: Some(&packages),
    };

    // Full mode (`doc: true`): signature + first doc line, no multi-line preview.
    let out = content_candidates(
        root,
        None,
        None,
        fallback,
        &packages,
        selection,
        &request,
        rows.clone(),
        Vec::new(),
        SignatureRows {
            fresh: false,
            doc: true,
        },
        &mut Vec::new(),
    )
    .expect("no-snapshot content candidates");

    assert_eq!(out.candidates.len(), 3);
    let fn_row = &out.candidates[0];
    assert_eq!(
        fn_row.qualified_name.as_deref(),
        Some("demo_pkg::scorer::compute_score")
    );
    assert_eq!(fn_row.item_kind, Some(ItemKind::Function));
    assert_eq!(fn_row.visibility.as_deref(), Some("pub"));
    assert_eq!(
        fn_row.signature,
        Some(serde_json::json!("pub fn compute_score(x: u32) -> u32"))
    );
    assert_eq!(fn_row.doc.as_deref(), Some("Compute the widget score."));
    assert_eq!(fn_row.preview, None, "no multi-line raw preview");
    assert_eq!(fn_row.line_start, Some(1));
    assert_eq!(fn_row.line_end, Some(5));
    let details = fn_row.details.as_ref().unwrap();
    assert_eq!(details["resolved"], false);
    assert!(details.get("symbol_kind").is_none(), "{details}");
    assert!(details.get("module_path").is_none(), "{details}");

    let mod_row = &out.candidates[1];
    assert_eq!(
        mod_row.qualified_name.as_deref(),
        Some("demo_pkg::scorer::sub")
    );
    assert_eq!(mod_row.kind, Some(NodeKind::Module));
    assert_eq!(mod_row.item_kind, None);
    assert_eq!(mod_row.preview, None);

    let type_row = &out.candidates[2];
    assert_eq!(
        type_row.qualified_name.as_deref(),
        Some("demo_pkg::scorer::Alias")
    );
    assert_eq!(type_row.item_kind, Some(ItemKind::TypeAlias));

    // Hybrid with no snapshot keeps every BM25 row, fused in BM25 order, and each row keeps
    // `resolved: false` next to its leg details.
    let hybrid_request = ByContentParams {
        query: request.query.clone(),
        kind: ByContentKind::Hybrid,
        scope: None,
        embedding_profile: None,
        filters: Default::default(),
        include_tests: None,
        include_examples: None,
    };
    let hybrid = content_candidates(
        root,
        None,
        None,
        fallback,
        &packages,
        selection,
        &hybrid_request,
        rows.clone(),
        Vec::new(),
        SignatureRows {
            fresh: false,
            doc: true,
        },
        &mut Vec::new(),
    )
    .expect("no-snapshot hybrid candidates");
    let names: Vec<_> = hybrid
        .candidates
        .iter()
        .map(|c| c.qualified_name.clone())
        .collect();
    let text_names: Vec<_> = out
        .candidates
        .iter()
        .map(|c| c.qualified_name.clone())
        .collect();
    assert_eq!(names, text_names, "the text order, not an empty list");
    for (rank, row) in hybrid.candidates.iter().enumerate() {
        let details = row.details.as_ref().unwrap();
        assert_eq!(details["resolved"], false, "{details}");
        assert_eq!(details["bm25_rank"], rank + 1, "{details}");
        assert_eq!(row.match_info.fused_from, vec![MatchSource::Bm25]);
    }

    // Summary mode (`doc: false`): omits `doc`, keeps one-line `signature`.
    let summary_out = content_candidates(
        root,
        None,
        None,
        fallback,
        &packages,
        selection,
        &request,
        rows,
        Vec::new(),
        SignatureRows {
            fresh: false,
            doc: false,
        },
        &mut Vec::new(),
    )
    .expect("summary mode");
    assert_eq!(summary_out.candidates[0].doc, None);
    assert!(summary_out.candidates[0].signature.is_some());
}

/// kNN fix 6.3: on a stale snapshot or with no snapshot at all, BM25 classifies roles in three
/// steps (stale `RoleMap` -> package path rules -> `Unknown`), hides `Test`/`ExampleBench` by
/// default with `hidden_hits`, and restores them when `include_tests` / `include_examples` are set.
#[test]
fn knn_6_3_stale_and_missing_snapshot_bm25_apply_three_step_role_filter() {
    use rmc_tools_test_support::role_fixture::RoleFixture;

    let fixture = RoleFixture::new("knn-6-3-stale-roles");
    let snap = &fixture.snapshot;
    let roles = RoleMap::for_snapshot(snap).unwrap();

    // Add brand-new files not present in the stale snapshot (tests/, examples/, src/, unknown).
    let root = fixture.root();
    std::fs::create_dir_all(root.join("app/tests")).unwrap();
    std::fs::create_dir_all(root.join("app/examples")).unwrap();
    std::fs::create_dir_all(root.join("scripts")).unwrap();
    std::fs::write(
        root.join("app/tests/added_test.rs"),
        "pub fn added_test_fn() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/examples/added_ex.rs"),
        "pub fn added_example_fn() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/src/added_prod.rs"),
        "pub fn added_prod_fn() {}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("scripts/added_unknown.rs"),
        "pub fn added_unknown_fn() {}\n",
    )
    .unwrap();

    let ws = rmc_workspace_fs::WorkspaceRoot::open(root).unwrap();
    let packages = WorkspacePackages::discover(&ws.handle());
    let fallback = FallbackRoles {
        packages: Some(&packages),
    };

    let make_row = |file: &str, sym: &str, score: f32| -> Bm25Row {
        let chunk: rmc_engine_search::CodeChunk = serde_json::from_value(serde_json::json!({
            "id": rmc_engine_search::ChunkId::new(),
            "content": format!("pub fn {sym}() {{}}"),
            "context": {
                "file_path": file,
                "module_path": ["crate"],
                "symbol_name": sym,
                "symbol_kind": "function",
                "imports": [],
                "outgoing_calls": [],
                "line_start": 1,
                "line_end": 1,
            },
        }))
        .unwrap();
        (chunk.id, score, chunk)
    };

    let rows = vec![
        make_row("app/tests/added_test.rs", "added_test_fn", 10.0),
        make_row("app/examples/added_ex.rs", "added_example_fn", 9.0),
        make_row("app/src/added_prod.rs", "added_prod_fn", 8.0),
        make_row("scripts/added_unknown.rs", "added_unknown_fn", 7.0),
    ];

    // Check 3-step classification both WITH the stale snapshot and with NO snapshot (`None`).
    for (label, snap_opt, roles_opt) in [
        ("stale_snapshot", Some(snap), Some(roles.as_ref())),
        ("no_snapshot", None, None),
    ] {
        let mapped = map_content_rows(snap_opt, roles_opt, fallback, root, &rows);
        assert_eq!(
            mapped,
            vec![
                ContentRow::Chunk {
                    role: Some(CodeRole::Test)
                },
                ContentRow::Chunk {
                    role: Some(CodeRole::ExampleBench)
                },
                ContentRow::Chunk {
                    role: Some(CodeRole::Production)
                },
                ContentRow::Chunk {
                    role: Some(CodeRole::Unknown)
                },
            ],
            "{label}: unexpected 3-step role classification"
        );

        // Default role filter hides Test and ExampleBench, keeps Production and Unknown.
        let make_req = |include_tests: Option<bool>| ByContentParams {
            query: "added".to_string(),
            kind: ByContentKind::Text,
            scope: None,
            embedding_profile: None,
            filters: Default::default(),
            include_tests,
            include_examples: None,
        };
        let req_default = make_req(None);
        let (sel_default, _) = ContentRoles::from_params(&req_default);
        let out_default = content_candidates(
            root,
            snap_opt,
            roles_opt,
            fallback,
            &packages,
            sel_default,
            &req_default,
            rows.clone(),
            Vec::new(),
            SignatureRows {
                fresh: false,
                doc: true,
            },
            &mut Vec::new(),
        )
        .unwrap();
        let names_default: Vec<&str> = out_default
            .candidates
            .iter()
            .filter_map(|c| c.qualified_name.as_deref())
            .collect();
        assert_eq!(
            names_default,
            vec!["app::added_prod_fn", "added_unknown_fn"],
            "{label}: default hides test & example"
        );
        assert_eq!(out_default.unknown_role_rows, 1, "{label}");
        let hidden = out_default.hidden_hits.into_counts();
        assert_eq!(hidden.get("test"), Some(&1), "{label}: {hidden:?}");
        assert_eq!(hidden.get("example_bench"), Some(&1), "{label}: {hidden:?}");

        // `include_tests: true` brings `added_test_fn` back while keeping example hidden.
        let req_tests = make_req(Some(true));
        let (sel_tests, _) = ContentRoles::from_params(&req_tests);
        let out_tests = content_candidates(
            root,
            snap_opt,
            roles_opt,
            fallback,
            &packages,
            sel_tests,
            &req_tests,
            rows.clone(),
            Vec::new(),
            SignatureRows {
                fresh: false,
                doc: true,
            },
            &mut Vec::new(),
        )
        .unwrap();
        let names_tests: Vec<&str> = out_tests
            .candidates
            .iter()
            .filter_map(|c| c.qualified_name.as_deref())
            .collect();
        assert!(
            names_tests.contains(&"app::added_test_fn"),
            "{label}: include_tests=true must return tests/ row: {names_tests:?}"
        );
        assert!(
            !names_tests.contains(&"app::added_example_fn"),
            "{label}: example stays hidden until include_examples=true: {names_tests:?}"
        );
    }
}

#[test]
fn issue_22_chunk_visibility_normalizes_pub_self_to_private() {
    for (sig, expected) in [
        ("pub(self) fn helper()", Some("private")),
        ("pub( self ) fn helper()", Some("private")),
        ("pub (self) fn secret()", Some("private")),
        ("pub ( in self ) fn secret()", Some("private")),
        ("pub(crate) fn internal()", Some("pub(crate)")),
        ("pub (crate) fn internal()", Some("pub(crate)")),
        ("pub ( in crate::a ) fn scoped()", Some("pub(in crate::a)")),
        ("pub fn open()", Some("pub")),
        ("pub_helper()", None),
        ("fn hidden()", None),
    ] {
        assert_eq!(chunk_visibility(Some(sig)).as_deref(), expected, "{sig}");
    }
}
