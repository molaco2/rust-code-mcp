// rmc-boundary: legacy-cargo
use super::*;
use crate::discover::test_support::*;
use crate::discover::*;
use rmc_tools_test_support::on_point_fixture::{VOYAGE_PROFILE, test_profile_backend};
use std::path::Path;

#[test]
fn requires_item_embeddings_message_names_profile_and_build_command() {
    // Fresh snapshot but an empty per-profile cache: the diagnostic must name the
    // active profile, state coverage, and give the exact copy-pasteable remedy.
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small")
        .expect("local-cpu-small profile resolves");
    let readiness = rmc_runtime::readiness::Readiness {
        snapshot: None,
        snapshot_state: rmc_runtime::readiness::SnapshotState::Fresh,
        embedded_items_for_profile: 0,
        total_eligible_items: 12,
        bm25_available: false,
        bm25_state: rmc_runtime::readiness::Bm25State::Missing,
        diagnostics: Vec::new(),
    };
    let mut diagnostics = Vec::new();
    append_semantic_readiness_diagnostics(&mut diagnostics, "/tmp/ws", &readiness, &backend);
    match diagnostics.as_slice() {
        [
            DiscoverDiagnostic::RequiresItemEmbeddings {
                embedding_profile,
                cached_count,
                eligible_count,
                setup_action,
                message,
                ..
            },
        ] => {
            assert_eq!(embedding_profile.as_deref(), Some("local-cpu-small"));
            assert_eq!(*cached_count, 0);
            assert_eq!(*eligible_count, 12);
            assert_eq!(
                serde_json::to_value(setup_action).unwrap(),
                serde_json::json!({
                    "tool": "workspace",
                    "arguments": {
                        "workspace": "/tmp/ws",
                        "action": "prepare",
                        "embed_items": true,
                        "embedding_profile": "local-cpu-small",
                    }
                })
            );
            assert!(message.contains("local-cpu-small"), "{message}");
            assert!(
                message.contains(
                    "workspace(action=\"prepare\", embed_items=true, embedding_profile=\"local-cpu-small\")"
                ),
                "{message}"
            );
            assert!(message.contains("0 / 12"), "{message}");
        }
        other => panic!("expected one RequiresItemEmbeddings diagnostic, got {other:?}"),
    }
}

#[test]
fn cost_estimate_diagnostic_reports_ok_status() {
    let mut response = empty_response("cluster", "/tmp/ws".to_string(), cluster_page());
    response.diagnostics.push(DiscoverDiagnostic::CostEstimate {
        substrate: "item",
        seed_count: 2904,
        candidate_pair_count: 4_215_156,
        scored_pair_cap: DEFAULT_MAX_SCORED_PAIRS,
        would_truncate: true,
        message: "estimate".to_string(),
    });
    // Empty candidates + a cost estimate is a preflight (unanswered, complete, non-exhaustive).
    assert_eq!(
        compute_response_facts(&response),
        StatusFacts {
            answered: false,
            complete: true,
            exhaustive: false,
        }
    );
}

#[test]
fn cost_warning_reports_partial_over_empty() {
    let mut response = empty_response("cluster", "/tmp/ws".to_string(), cluster_page());
    response.diagnostics.push(DiscoverDiagnostic::CostWarning {
        reason: "scan_skipped_max_scan_items",
        substrate: Some("item"),
        seed_count: Some(2904),
        candidate_pair_count: 4_215_156,
        scored_pair_count: None,
        scored_pair_cap: DEFAULT_MAX_SCORED_PAIRS,
        cap: None,
        actions: Vec::new(),
        message: "skipped".to_string(),
    });
    // A cost warning marks the scan non-exhaustive even when it left zero rows.
    assert_eq!(
        compute_response_facts(&response),
        StatusFacts {
            answered: false,
            complete: true,
            exhaustive: false,
        }
    );
}

#[test]
fn external_dirty_diagnostic_is_advisory_and_does_not_flip_status() {
    let page = cluster_page();
    // WITH candidates → an ExternalDirty advisory leaves the healthy `Ok` facts intact.
    let mut ok = empty_response("lookup", "/tmp/ws".to_string(), page);
    ok.candidates.push(candidate_from_finding(
        "krate::thing".to_string(),
        None,
        None,
        MatchSource::Structural,
        1,
        None,
    ));
    ok.diagnostics.push(DiscoverDiagnostic::ExternalDirty {
        changed_files: vec!["src/a.rs".to_string()],
        changed_files_total_count: 1,
        changed_files_cap: 20,
        changed_files_page: None,
        remediation: "drift".to_string(),
    });
    assert_eq!(compute_response_facts(&ok), StatusFacts::of_word("ok"));

    // WITHOUT candidates → it stays Empty; the advisory must NOT flip it to RequiresSetup/Stale.
    let mut empty = empty_response("lookup", "/tmp/ws".to_string(), page);
    empty.diagnostics.push(DiscoverDiagnostic::ExternalDirty {
        changed_files: vec!["src/a.rs".to_string()],
        changed_files_total_count: 1,
        changed_files_cap: 20,
        changed_files_page: None,
        remediation: "drift".to_string(),
    });
    assert_eq!(
        compute_response_facts(&empty),
        StatusFacts::of_word("empty")
    );
}

#[test]
fn usable_hybrid_with_setup_diagnostics_is_partial_not_requires_setup() {
    // M-073 / H-403: hybrid (or any mode) that already returned candidates must not
    // claim requires_setup just because one retrieval leg is missing/stale.
    let page = cluster_page();
    let mut response = empty_response("by_content", "/tmp/ws".to_string(), page);
    response.candidates.push(candidate_from_finding(
        "krate::usable".to_string(),
        None,
        None,
        MatchSource::VectorItem,
        1,
        None,
    ));
    response
        .diagnostics
        .push(DiscoverDiagnostic::RequiresChunkIndex {
            index: "bm25_chunks",
            state: IndexState::Stale,
            embedding_profile: None,
            path: Some("bm25".to_string()),
            setup_action: SetupAction::workspace_prepare_bm25("/tmp/ws", true),
            message: "BM25 index is stale".to_string(),
        });
    response
        .diagnostics
        .push(DiscoverDiagnostic::PartialCoverage {
            mode: "by_content".to_string(),
            reason:
                "hybrid requested but one retrieval leg produced no candidates or was unavailable"
                    .to_string(),
        });
    assert_eq!(
        compute_response_facts(&response),
        StatusFacts::of_word("partial")
    );

    // Empty candidates still require setup — the call produced nothing usable.
    let mut empty = empty_response("by_content", "/tmp/ws".to_string(), page);
    empty
        .diagnostics
        .push(DiscoverDiagnostic::RequiresChunkIndex {
            index: "bm25_chunks",
            state: IndexState::Missing,
            embedding_profile: None,
            path: Some("bm25".to_string()),
            setup_action: SetupAction::workspace_prepare_bm25("/tmp/ws", false),
            message: "BM25 index is missing".to_string(),
        });
    assert_eq!(
        compute_response_facts(&empty),
        StatusFacts::of_word("requires_setup")
    );
}

#[test]
fn a_scan_that_can_miss_rows_never_gives_empty() {
    // output-7 step 2: a structural role with uncertain regions found nothing. It is not a proof
    // of absence, so `exhaustive` is false, not `empty` (`exhaustive: true`).
    let page = cluster_page();
    let partial = || DiscoverDiagnostic::PartialCoverage {
        mode: "structural".to_string(),
        reason: "7527 recursion-check region(s) have explicit call-graph uncertainty".to_string(),
    };
    let mut miss = empty_response("structural", "/tmp/ws".to_string(), page);
    miss.diagnostics.push(partial());
    assert_eq!(
        compute_response_facts(&miss),
        StatusFacts {
            answered: false,
            complete: true,
            exhaustive: false,
        }
    );

    // The same scan with rows gives a partial list.
    let mut rows = empty_response("structural", "/tmp/ws".to_string(), page);
    rows.candidates.push(candidate_from_finding(
        "krate::recursive".to_string(),
        None,
        None,
        MatchSource::Structural,
        1,
        None,
    ));
    rows.diagnostics.push(partial());
    assert_eq!(
        compute_response_facts(&rows),
        StatusFacts::of_word("partial")
    );

    // A scan that read every candidate proves the absence; an advisory diagnostic does not
    // change that.
    let mut proved = empty_response("structural", "/tmp/ws".to_string(), page);
    assert_eq!(
        compute_response_facts(&proved),
        StatusFacts::of_word("empty")
    );
    proved.diagnostics.push(DiscoverDiagnostic::ExternalDirty {
        changed_files: vec!["src/a.rs".to_string()],
        changed_files_total_count: 1,
        changed_files_cap: 20,
        changed_files_page: None,
        remediation: "drift".to_string(),
    });
    assert_eq!(
        compute_response_facts(&proved),
        StatusFacts::of_word("empty")
    );
}

#[test]
fn discover_readiness_names_active_embedding_profile() {
    let reg = ProfileRegistry::default();
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small")
        .expect("local-cpu-small profile resolves");
    let readiness = rmc_runtime::readiness::Readiness {
        snapshot: None,
        snapshot_state: rmc_runtime::readiness::SnapshotState::Missing,
        embedded_items_for_profile: 0,
        total_eligible_items: 0,
        bm25_available: false,
        bm25_state: rmc_runtime::readiness::Bm25State::Missing,
        diagnostics: Vec::new(),
    };
    let paths = ProjectPaths::from_directory(Path::new("/tmp/ws"), &backend);
    let report = discover_readiness(&readiness, &paths, &backend, "/tmp/ws", &reg);
    assert_eq!(report.active_embedding_profile, "local-cpu-small");
    assert_eq!(
        report.item_embeddings.profile.as_deref(),
        Some("local-cpu-small")
    );
    // output-9 step 6: the server default is the active profile here, so it is not repeated,
    // and a missing snapshot reads no other profile.
    assert!(report.default_embedding_profile.is_none());
    assert!(report.other_item_embeddings.is_empty());

    // A request with another profile names the server default.
    let voyage = test_profile_backend(VOYAGE_PROFILE);
    let report = discover_readiness(&readiness, &paths, &voyage, "/tmp/ws", &reg);
    assert_eq!(report.active_embedding_profile, "openrouter-voyage-code-4");
    assert_eq!(
        report.default_embedding_profile.as_deref(),
        Some("local-cpu-small")
    );
}

/// output-9 step 6: a stored embedder that is not the request's gives its own readiness, with
/// its profile, counts, state, and the build request that completes it.
#[test]
fn another_stored_embedder_gives_its_own_readiness() {
    let voyage = test_profile_backend(VOYAGE_PROFILE);
    let stored = |item_counts| rmc_runtime::readiness::StoredEmbedderCoverage {
        embedder_version: voyage.identity(),
        profile: Some("openrouter-voyage-code-4".to_string()),
        units: 9_000,
        item_counts,
    };
    let ready =
        stored_embedder_status(&stored(Some((8_151, 8_151))), "/tmp/ws").expect("countable");
    assert_eq!(ready.state, IndexState::Ready);
    assert_eq!(ready.profile.as_deref(), Some("openrouter-voyage-code-4"));
    assert_eq!(ready.count, Some(8_151));
    assert_eq!(ready.eligible_count, Some(8_151));
    assert!(ready.setup_action.is_none());
    assert_eq!(ready.fingerprint, Some(voyage.display_identity()));
    let partial =
        stored_embedder_status(&stored(Some((100, 8_151))), "/tmp/ws").expect("countable");
    assert_eq!(partial.state, IndexState::Partial);
    assert_eq!(
        partial.setup_action,
        Some(SetupAction::workspace_prepare_embeddings(
            "/tmp/ws",
            Some("openrouter-voyage-code-4"),
        ))
    );
    assert!(stored_embedder_status(&stored(None), "/tmp/ws").is_none());
}

/// Step 11 (output-7): the last pass gives each value one time. A `raw_score` that is the same as
/// the `score` as serialized goes (a different one stays), and the snapshot fingerprint is only
/// `readiness.hypergraph.fingerprint`: the response has no top-level copy of it.
#[test]
fn the_final_response_gives_each_score_and_the_fingerprint_once() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small")
        .expect("local-cpu-small profile resolves");
    let readiness = rmc_runtime::readiness::Readiness {
        snapshot: None,
        snapshot_state: rmc_runtime::readiness::SnapshotState::Missing,
        embedded_items_for_profile: 0,
        total_eligible_items: 0,
        bm25_available: false,
        bm25_state: rmc_runtime::readiness::Bm25State::Missing,
        diagnostics: Vec::new(),
    };
    let paths = ProjectPaths::from_directory(Path::new("/tmp/ws"), &backend);
    let mut repeated = crate::discover::candidates::candidate_from_node(
        &test_function_node(),
        MatchSource::Bm25,
        ScoreKind::Relevance,
        1,
    );
    repeated.match_info.score = Some(40.996_7);
    repeated.match_info.raw_score = Some(40.996_71);
    let mut different = repeated.clone();
    different.match_info.raw_score = Some(3.5);
    let mut response = response_with_candidates(
        "by_content",
        "/tmp/ws",
        None,
        crate::response::ListMeta {
            total_match_count: 2,
            offset: 0,
            limit: 8,
            summary: false,
            returned_match_count: 2,
            ..Default::default()
        },
        vec![repeated, different],
        Vec::new(),
    );
    let reg = ProfileRegistry::default();
    let mut report = discover_readiness(&readiness, &paths, &backend, "/tmp/ws", &reg);
    report.hypergraph.fingerprint = Some("39a20f34".to_string());
    response.readiness = Some(report);
    finalize_response(&mut response, std::time::Instant::now());
    assert_eq!(response.candidates[0].match_info.raw_score, None);
    assert_eq!(response.candidates[1].match_info.raw_score, Some(3.5));
    let json = serde_json::to_value(&response).unwrap();
    assert!(json.get("fingerprint").is_none(), "{json:#}");
    assert!(json.get("fingerprints").is_none(), "{json:#}");
    assert_eq!(json["readiness"]["hypergraph"]["fingerprint"], "39a20f34");
    assert!(
        json["candidates"][0]["match"].get("raw_score").is_none(),
        "{json:#}"
    );
}

#[test]
fn empty_page_with_positive_total_is_not_empty_and_preserves_degraded_and_incomplete_statuses() {
    // 1. Out-of-range page on a healthy lookup with 1 total match -> Ok, NOT Empty.
    let mut past_end = response_with_candidates(
        "lookup",
        "/tmp/ws",
        None,
        crate::response::ListMeta {
            total_match_count: 1,
            offset: 1,
            limit: 10,
            summary: false,
            returned_match_count: 0,
            ..Default::default()
        },
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        compute_response_facts(&past_end),
        StatusFacts::of_word("ok")
    );

    // 2. Same out-of-range page with non-advisory DeclarationsIncomplete -> stays Incomplete.
    past_end
        .diagnostics
        .push(DiscoverDiagnostic::DeclarationsIncomplete {
            mode: "lookup",
            scope: "workspace".to_string(),
            state: "incomplete",
            gap_count: 1,
            gaps: Vec::new(),
            unavailable_files: 0,
            unavailable_file_compilations: None,
            unavailable_files_lower_bound: false,
            unavailable: Vec::new(),
            truncated: false,
            incomplete_crates: Vec::new(),
            incomplete_crate_count: 0,
            bindings: None,
            advisory: false,
            message: "incomplete declarations".to_string(),
            lean_message: String::new(),
        });
    assert_eq!(
        compute_response_facts(&past_end),
        StatusFacts::of_word("incomplete")
    );

    // 3. Structural audit with `summary: true` at offset 0 and positive findings -> Ok (clean)
    //    or Partial (with uncertainty), NEVER Empty.
    let mut summary_audit = response_with_candidates(
        "structural",
        "/tmp/ws",
        None,
        crate::response::ListMeta {
            total_match_count: 2,
            offset: 0,
            limit: 50,
            summary: true,
            returned_match_count: 0,
            ..Default::default()
        },
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        compute_response_facts(&summary_audit),
        StatusFacts::of_word("ok")
    );
    summary_audit
        .diagnostics
        .push(DiscoverDiagnostic::PartialCoverage {
            mode: "structural".to_string(),
            reason: "1 uncertain region".to_string(),
        });
    assert_eq!(
        compute_response_facts(&summary_audit),
        StatusFacts::of_word("partial")
    );

    // 4. Genuine zero matches (`total_match_count == 0`, clean scan) -> Empty.
    let zero_summary = response_with_candidates(
        "structural",
        "/tmp/ws",
        None,
        crate::response::ListMeta {
            total_match_count: 0,
            offset: 0,
            limit: 50,
            summary: true,
            returned_match_count: 0,
            ..Default::default()
        },
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(
        compute_response_facts(&zero_summary),
        StatusFacts::of_word("empty")
    );

    // 5. Degraded stale/setup branches still inspect page contents (empty page keeps complete=false,
    //    exhaustive=false even if total_match_count were non-zero).
    let mut stale_empty_page = response_with_candidates(
        "by_content",
        "/tmp/ws",
        None,
        crate::response::ListMeta {
            total_match_count: 1,
            offset: 1,
            limit: 10,
            summary: false,
            returned_match_count: 0,
            ..Default::default()
        },
        Vec::new(),
        vec![DiscoverDiagnostic::StaleSnapshot {
            workspace_root: "/tmp/ws".to_string(),
            snapshot_fingerprint: "old".to_string(),
            current_fingerprint: "new".to_string(),
            setup_action: SetupAction::workspace_prepare("/tmp/ws"),
            message: "stale".to_string(),
        }],
    );
    assert_eq!(
        compute_response_facts(&stale_empty_page),
        StatusFacts {
            answered: true,
            complete: false,
            exhaustive: false,
        }
    );
    stale_empty_page.diagnostics = vec![DiscoverDiagnostic::RequiresHypergraph {
        setup_action: SetupAction::workspace_prepare("/tmp/ws"),
        message: "missing".to_string(),
    }];
    assert_eq!(
        compute_response_facts(&stale_empty_page),
        StatusFacts {
            answered: true,
            complete: false,
            exhaustive: false,
        }
    );
}

fn first_page() -> crate::response::ListPage {
    crate::response::ListPage {
        offset: 0,
        limit: 10,
        summary: false,
    }
}

/// A `declarations_incomplete` of `gap_count` gaps, with a gap sample and a crate list.
fn declarations() -> DiscoverDiagnostic {
    DiscoverDiagnostic::DeclarationsIncomplete {
        mode: "by_attribute",
        scope: "crate transport".to_string(),
        state: "incomplete",
        gap_count: 2,
        gaps: vec![DeclarationGapView {
            file: Some("crates/transport/src/lib.rs".to_string()),
            byte_start: Some(10),
            byte_end: Some(40),
            reason: "generated_macro".to_string(),
        }],
        unavailable_files: 0,
        unavailable_file_compilations: None,
        unavailable_files_lower_bound: false,
        unavailable: Vec::new(),
        truncated: false,
        incomplete_crates: vec!["transport".to_string()],
        incomplete_crate_count: 1,
        bindings: None,
        advisory: false,
        message: "the full message".to_string(),
        lean_message: "the one line".to_string(),
    }
}

/// On-point slice 4 removed the derive stopgap of slice 1: the build records no Declarations gap
/// for an audited derive, so every gap that a `declarations_incomplete` counts makes a miss
/// `incomplete`, and the diagnostic carries no `derive_only` or `stopgap` field.
#[test]
fn every_declaration_gap_makes_a_miss_incomplete() {
    let mut miss = empty_response("by_attribute", "/tmp/ws".to_string(), first_page());
    assert_eq!(compute_response_facts(&miss), StatusFacts::of_word("empty"));
    miss.diagnostics.push(declarations());
    assert_eq!(
        compute_response_facts(&miss),
        StatusFacts {
            answered: false,
            complete: false,
            exhaustive: true,
        }
    );
    let json = serde_json::to_value(&miss.diagnostics[0]).expect("serialize");
    assert!(
        json.get("derive_only").is_none() && json.get("stopgap").is_none(),
        "{json:#}"
    );
}

fn cluster_work(status: crate::response::ReadWorkStatus) -> crate::response::ReadWorkReport {
    crate::response::ReadWorkReport {
        status,
        estimate_only: false,
        scan_unit: "similarity_seed_items",
        estimated_scan_items: Some(3),
        estimated_candidate_pairs: Some(3),
        max_scan_items: None,
        max_scored_pairs: None,
        max_emitted_edges: None,
        scanned_items: Some(3),
        scored_pairs: Some(3),
        emitted_edges: Some(0),
        reason: None,
    }
}

/// On-point slice 1 (7.1.3, 7.1.5, 7.1.6): without `include_coverage` the final response sends
/// the one-line diagnostics and no `work` report for a full scan; with it, the detail stays.
#[test]
fn the_default_response_is_lean_and_include_coverage_keeps_the_detail() {
    let response = |include_coverage: bool| {
        let mut response = empty_response("cluster", "/tmp/ws".to_string(), first_page());
        response.include_coverage = include_coverage;
        response.diagnostics.push(declarations());
        response.work = Some(cluster_work(crate::response::ReadWorkStatus::Full));
        finalize_response(&mut response, std::time::Instant::now());
        serde_json::to_value(&response).expect("serialize")
    };
    let lean = response(false);
    assert!(lean.get("directory").is_none(), "{lean:#}");
    assert!(lean.get("work").is_none(), "{lean:#}");
    let line = &lean["diagnostics"][0];
    assert_eq!(line["kind"], "declarations_incomplete", "{lean:#}");
    assert_eq!(line["message"], "the one line");
    assert_eq!(line["gap_count"], 2);
    for detail in ["gaps", "incomplete_crates", "mode"] {
        assert!(line.get(detail).is_none(), "{detail}: {lean:#}");
    }
    let full = response(true);
    assert_eq!(full["work"]["scan"], "full", "{full:#}");
    assert_eq!(full["diagnostics"][0]["message"], "the full message");
    assert_eq!(
        full["diagnostics"][0]["gaps"][0]["reason"],
        "generated_macro"
    );
}

/// On-point slice 1 (7.1.6): `role_filter` is one line, "N hits hidden by role", and a line that
/// hides nothing is not sent.
#[test]
fn the_role_filter_is_one_line_of_hidden_hits() {
    let mut response = empty_response("lookup", "/tmp/ws".to_string(), first_page());
    push_role_filter_diagnostic(
        &mut response.diagnostics,
        "lookup",
        rmc_graph_similarity::RoleFilter::default(),
        rmc_graph_similarity::ExcludedByRole {
            test: 3,
            test_support: 0,
            example_bench: 0,
        },
        0,
    );
    finalize_response(&mut response, std::time::Instant::now());
    let value = serde_json::to_value(&response).expect("serialize");
    let line = &value["diagnostics"][0];
    assert_eq!(line["kind"], "role_filter", "{value:#}");
    assert_eq!(line["hidden"], 3);
    assert_eq!(line["by_role"]["test"], 3);
    assert_eq!(line["unit"], "hits");
    // On-point slice 6b (changed on purpose): `hidden`, `by_role` and `unit` give the count, so
    // the message gives only what to do.
    assert!(
        line["message"]
            .as_str()
            .is_some_and(|message| message == "pass include_tests=true to see them"),
        "{value:#}"
    );
    for echo in ["include_tests", "include_examples", "excluded_by_role"] {
        assert!(line.get(echo).is_none(), "{echo}: {value:#}");
    }

    let mut quiet = empty_response("lookup", "/tmp/ws".to_string(), first_page());
    quiet.diagnostics.push(test_role_filter_diag(0, 0, &[]));
    finalize_response(&mut quiet, std::time::Instant::now());
    assert!(quiet.diagnostics.is_empty(), "{:?}", quiet.diagnostics);
}

fn test_role_filter_diag(test: usize, test_support: usize, names: &[&str]) -> DiscoverDiagnostic {
    use rmc_graph_similarity::ExcludedByRole;
    DiscoverDiagnostic::RoleFilter {
        mode: "workspace_overview",
        include_tests: false,
        include_examples: false,
        unit: Some("items"),
        excluded_by_role: ExcludedByRole::default(),
        excluded_crates_by_role: ExcludedByRole {
            test,
            test_support,
            example_bench: 0,
        },
        excluded_crate_targets: names.iter().map(|s| (*s).to_owned()).collect(),
        unknown_role_items: 0,
        removed_rows_by_role: ExcludedByRole::default(),
        skipped_files_by_role: ExcludedByRole::default(),
        bm25_window: None,
        deprecated_parameter: None,
        message: String::new(),
        hidden_hits: None,
    }
}

#[test]
fn knn_6_1_readiness_omitted_for_non_empty_stale_and_deduplicates_setup_actions() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").unwrap();
    let readiness = rmc_runtime::readiness::Readiness {
        snapshot: None,
        snapshot_state: rmc_runtime::readiness::SnapshotState::Stale {
            current_fingerprint: "new_fp".to_string(),
            snapshot_fingerprint: "old_fp".to_string(),
        },
        embedded_items_for_profile: 0,
        total_eligible_items: 5,
        bm25_available: true,
        bm25_state: rmc_runtime::readiness::Bm25State::Fresh,
        diagnostics: Vec::new(),
    };
    let paths = ProjectPaths::from_directory(Path::new("/tmp/ws"), &backend);
    let mut diag = Vec::new();
    append_semantic_readiness_diagnostics(&mut diag, "/tmp/ws", &readiness, &backend);
    assert!(
        matches!(
            diag.first(),
            Some(DiscoverDiagnostic::StaleSnapshot { message, .. })
                if message.contains("stale_answer") && !message.contains("rmc-input-capture")
        ),
        "{diag:?}"
    );

    // Non-empty degraded stale answer does not need a readiness block.
    let mut non_empty = empty_response("by_content", "/tmp/ws".to_string(), first_page());
    non_empty.candidates.push(candidate_from_finding(
        "krate::item".to_string(),
        None,
        None,
        MatchSource::Bm25,
        1,
        None,
    ));
    non_empty.diagnostics = diag.clone();
    assert!(!response_needs_readiness(&non_empty));

    // Empty setup refusal still needs readiness, but duplicate setup_actions are stripped.
    let mut empty = empty_response("by_content", "/tmp/ws".to_string(), first_page());
    empty.diagnostics = diag;
    assert!(response_needs_readiness(&empty));
    let reg = ProfileRegistry::default();
    let mut report = discover_readiness(&readiness, &paths, &backend, "/tmp/ws", &reg);
    assert!(report.hypergraph.setup_action.is_some());
    assert!(report.item_embeddings.setup_action.is_some());
    deduplicate_readiness_setup_actions(&mut report, &empty.diagnostics);
    assert!(report.hypergraph.setup_action.is_none());
    assert!(report.item_embeddings.setup_action.is_none());
}

/// Final-review `03/I-3` / `01/I-11`: `finalize_response` omits the default all-capabilities
/// `summary.coverage` one-liner when `status.complete` is true and `include_coverage` is false,
/// while preserving it when `include_coverage: true` or `status.complete` is false.
#[test]
fn finalize_response_omits_contradictory_default_coverage_one_liner_when_complete() {
    let make = |include_coverage: bool, incomplete_diag: bool| {
        let mut response = empty_response("lookup", "/tmp/ws".to_string(), first_page());
        response.candidates.push(candidate_from_finding(
            "krate::item".to_string(),
            None,
            None,
            MatchSource::Bm25,
            1,
            None,
        ));
        response.list_meta.total_match_count = 1;
        response.list_meta.returned_match_count = 1;
        response.include_coverage = include_coverage;
        response.summary = Some(DiscoverSummary {
            coverage: Some(serde_json::json!({ "state": "incomplete", "gap_count": 33 })),
            ..DiscoverSummary::default()
        });
        if incomplete_diag {
            response.diagnostics.push(declarations());
        }
        finalize_response(&mut response, std::time::Instant::now());
        response
    };

    // Complete default response omits the contradictory coverage one-liner and empty summary.
    let complete_default = make(false, false);
    assert!(complete_default.status.complete);
    assert!(complete_default.summary.is_none(), "{complete_default:#?}");

    // Opt-in `include_coverage: true` keeps `summary.coverage` even when complete.
    let complete_opt_in = make(true, false);
    assert!(complete_opt_in.status.complete);
    assert!(
        complete_opt_in
            .summary
            .as_ref()
            .and_then(|s| s.coverage.as_ref())
            .is_some(),
        "{complete_opt_in:#?}"
    );

    // Incomplete default response keeps `summary.coverage`.
    let incomplete_default = make(false, true);
    assert!(!incomplete_default.status.complete);
    assert!(
        incomplete_default
            .summary
            .as_ref()
            .and_then(|s| s.coverage.as_ref())
            .is_some(),
        "{incomplete_default:#?}"
    );
}

#[test]
fn issue_06_suppress_default_embedding_nudge_respects_explicit_and_other_ready() {
    let backend = EmbeddingBackend::from_profile_name("local-cpu-small").expect("default profile");
    let paths = ProjectPaths::from_directory(Path::new("/tmp/ws"), &backend);
    let cases = [
        (0, Some(IndexState::Ready), false, false),
        (0, None, false, true),
        (0, Some(IndexState::Partial), false, true),
        (0, Some(IndexState::Ready), true, true),
        (3, Some(IndexState::Ready), false, true),
    ];
    for (embedded, other_state, explicit, keeps_action) in cases {
        let readiness = rmc_runtime::readiness::Readiness {
            snapshot: None,
            snapshot_state: rmc_runtime::readiness::SnapshotState::Fresh,
            embedded_items_for_profile: embedded,
            total_eligible_items: 12,
            bm25_available: true,
            bm25_state: rmc_runtime::readiness::Bm25State::Fresh,
            diagnostics: Vec::new(),
        };
        let mut report = discover_readiness(
            &readiness,
            &paths,
            &backend,
            "/tmp/ws",
            &ProfileRegistry::default(),
        );
        if let Some(state) = other_state {
            report.other_item_embeddings.push(IndexStatus {
                state,
                profile: Some("openrouter-voyage-code-4".to_string()),
                fingerprint: None,
                path: None,
                count: Some(if state == IndexState::Ready { 12 } else { 4 }),
                eligible_count: Some(12),
                stale_against: None,
                setup_action: None,
            });
        }
        suppress_default_embedding_nudge(&mut report, explicit);
        assert_eq!(
            report.item_embeddings.setup_action.is_some(),
            keeps_action,
            "embedded={embedded} other={other_state:?} explicit={explicit}"
        );
    }
}

#[test]
fn issue_07_role_filter_line_grammar_and_bounded_crate_names() {
    let render = |test, test_support, names: &[&str]| {
        let mut diag = test_role_filter_diag(test, test_support, names);
        diag.lean();
        assert!(!diag.is_empty_role_filter_line());
        match diag {
            DiscoverDiagnostic::RoleFilterLine { message, .. } => message,
            other => panic!("expected role_filter line: {other:?}"),
        }
    };

    assert_eq!(
        render(0, 1, &["locomotion_analytic"]),
        "pass include_tests=true to see them; 1 crate target left out by role (locomotion_analytic)"
    );
    assert_eq!(
        render(0, 1, &[]),
        "pass include_tests=true to see them; 1 crate target left out by role"
    );
    assert_eq!(
        render(1, 1, &["z_it (test)", "a_support"]),
        "pass include_tests=true to see them; 2 crate targets left out by role (a_support, z_it (test))"
    );
    assert_eq!(
        render(7, 0, &["g", "f", "e", "d", "c", "b", "a"]),
        "pass include_tests=true to see them; 7 crate targets left out by role (a, b, c, d, e, +2 more)"
    );
}

fn aggregate(kind: &'static str, role: &str, rows: serde_json::Value) -> DiscoverResponse {
    let mut resp = empty_response(kind, "/tmp/ws".to_string(), first_page());
    resp.rows_only = kind == "structural_summary" && role != "dead_pub_report";
    resp.summary = Some(DiscoverSummary {
        structural_aggregate: Some(StructuralAggregate {
            role: role.to_string(),
            rows,
            rows_meta: None,
        }),
        ..DiscoverSummary::default()
    });
    resp
}

#[test]
fn issue_11_structural_summary_aggregate_answered_status() {
    let mk = |kind: &'static str, role: &str, key: &str, count: u64, rows_only: bool| {
        let mut resp = aggregate(kind, role, serde_json::json!({ "totals": { key: count } }));
        resp.rows_only = rows_only;
        resp
    };
    let check = |kind, role, key, count, rows_only, word| {
        let resp = mk(kind, role, key, count, rows_only);
        assert_eq!(compute_response_facts(&resp), StatusFacts::of_word(word));
    };
    let s = "structural_summary";
    check(s, "forbidden_dependencies", "rule_count", 2, true, "ok");
    check(s, "forbidden_dependencies", "rule_count", 0, true, "empty");
    check(s, "dead_pub_report", "crate_count", 2, false, "ok");
    check(s, "dead_pub_report", "crate_count", 0, false, "empty");
    check(s, "crate_edges", "edge_count", 0, true, "empty");
    check(s, "name_collisions", "module_shadows", 0, true, "empty");
    check("structural", "unsafe", "finding_total", 0, false, "empty");

    let mut incomplete = mk(s, "forbidden_dependencies", "rule_count", 2, true);
    incomplete.diagnostics.push(declarations());
    assert_eq!(
        compute_response_facts(&incomplete),
        StatusFacts::of_word("incomplete")
    );

    let mut refused = mk(s, "forbidden_dependencies", "rule_count", 2, true);
    refused
        .diagnostics
        .push(DiscoverDiagnostic::RequiresHypergraph {
            setup_action: SetupAction::workspace_prepare("/tmp/ws"),
            message: "missing".to_string(),
        });
    assert_eq!(
        compute_response_facts(&refused),
        StatusFacts::of_word("requires_setup")
    );
}

#[test]
fn clean_zero_finding_name_collisions_and_cluster_set_answered_true() {
    use serde_json::json;
    let s = "structural_summary";
    let nc = |n| aggregate(s, "name_collisions", json!({"totals": {"crate_count": n}}));
    let cl = |n| aggregate("cluster", "semantic_overlaps", json!({"seed_count": n}));
    let (ok, empty) = (StatusFacts::of_word("ok"), StatusFacts::of_word("empty"));
    assert_eq!(compute_response_facts(&nc(2)), ok);
    assert_eq!(compute_response_facts(&nc(0)), empty);
    assert_eq!(compute_response_facts(&cl(12)), ok);
    assert_eq!(compute_response_facts(&cl(0)), empty);

    for status in [ReadWorkStatus::Capped, ReadWorkStatus::Skipped] {
        let mut resp = cl(12);
        resp.work = Some(cluster_work(status));
        let facts = compute_response_facts(&resp);
        assert!(!facts.answered && facts.complete && !facts.exhaustive);
    }
}

#[test]
fn v6_slice_3_outline_response_sets_answered_and_tracks_truncation() {
    let mut resp = empty_response("list_contents", "/tmp/ws".to_string(), first_page());
    resp.outline = Some("// === src/lib.rs (1 lines) ===\npub fn a() { ... } // #L1-L1".into());
    resp.summary = Some(DiscoverSummary {
        mode_metadata: Some(serde_json::json!({
            "format": "outline",
            "files_included": 1,
            "files_total": 1,
            "truncated": false,
            "parse_fallbacks": [],
        })),
        ..DiscoverSummary::default()
    });
    assert_eq!(compute_response_facts(&resp), StatusFacts::of_word("ok"));

    resp.summary.as_mut().unwrap().mode_metadata = Some(serde_json::json!({
        "format": "outline",
        "files_included": 1,
        "files_total": 2,
        "truncated": true,
        "parse_fallbacks": [],
    }));
    let trunc = compute_response_facts(&resp);
    assert!(trunc.answered && trunc.complete && !trunc.exhaustive);

    // Non-outline mode_metadata.truncated does not trigger outline truncation.
    resp.summary.as_mut().unwrap().mode_metadata = Some(serde_json::json!({
        "format": "rows",
        "truncated": true,
    }));
    assert!(compute_response_facts(&resp).exhaustive);
}

#[test]
fn issue_22_by_signature_preserves_visibility_in_lean_rows() {
    let mut row = crate::discover::candidates::candidate_from_node(
        &test_function_node(),
        MatchSource::Signature,
        ScoreKind::Boolean,
        1,
    );
    row.signature = Some(serde_json::json!("pub fn compute()"));
    row.details = Some(serde_json::json!({ "visibility": "pub" }));
    let mut response = response_with_candidates(
        "by_signature",
        "ws",
        None,
        crate::response::ListMeta {
            total_match_count: 1,
            returned_match_count: 1,
            limit: 50,
            ..Default::default()
        },
        vec![row],
        Vec::new(),
    );
    finalize_response(&mut response, std::time::Instant::now());
    assert_eq!(response.candidates[0].visibility.as_deref(), Some("pub"));
    assert!(response.candidates[0].details.is_none());
}

#[test]
fn issue_23_lean_rows_strips_duplicate_details_item_kind_and_visibility() {
    let mut node = test_function_node();
    node.item_kind = Some(ItemKind::AssocFunction);
    node.visibility = Some("pub(self)".to_owned());
    let mut row = crate::discover::candidates::candidate_from_node(
        &node,
        MatchSource::Structural,
        ScoreKind::Boolean,
        1,
    );
    row.details = Some(serde_json::json!({
        "item_kind": "AssocFunction",
        "visibility": "pub(in self)",
        "missing_derives": ["Debug"],
    }));
    let mut collapse = row.clone();
    collapse.visibility = Some("pub(self)".to_owned());
    collapse.details = Some(serde_json::json!({
        "item_kind": "AssocFunction",
        "visibility": "pub(in self)",
    }));
    let mut response = response_with_candidates(
        "structural",
        "ws",
        None,
        crate::response::ListMeta {
            total_match_count: 2,
            returned_match_count: 2,
            limit: 50,
            ..Default::default()
        },
        vec![row, collapse],
        Vec::new(),
    );
    finalize_response(&mut response, std::time::Instant::now());
    let wire = serde_json::to_value(&response.candidates[0]).unwrap();
    assert_eq!(wire["item_kind"], "assoc_function", "{wire:#}");
    assert_eq!(wire["visibility"], "private", "{wire:#}");
    assert!(wire.get("node_kind").is_none(), "{wire:#}");
    assert_eq!(
        wire["details"],
        serde_json::json!({ "missing_derives": ["Debug"] })
    );
    let collapsed_wire = serde_json::to_value(&response.candidates[1]).unwrap();
    assert_eq!(collapsed_wire["item_kind"], "assoc_function");
    assert!(
        collapsed_wire.get("details").is_none(),
        "{collapsed_wire:#}"
    );
}
