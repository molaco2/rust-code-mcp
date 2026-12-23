use super::*;
use crate::test_support::{
    CodemapArgs, TESTS_ONLY_LIB_RS, assert_codemap_wire_blocks, cfg_test_heavy_lib_rs,
    escaping_seed_hit, flooded_test_then_prod_seed_hits, graph_runtime, run_codemap, run_json,
    run_typed, run_typed_raw, standalone_runtime, test_tempdir, with_workspace_snapshot,
    write_single_unit_inputs, write_static_crate,
};
use rmc_engine_embeddings::{EmbeddingBackend, EmbeddingGenerator};
use rmc_graph_model::{EmbeddingRecord, INPUT_POLICY_VERSION};
use std::path::Path;

fn resolve_fresh_reranker(
    policy: EmbeddingPolicy,
    backend: Option<&EmbeddingBackend>,
    has_prompt: bool,
    allow_full_embed: Option<bool>,
    embedded_items_for_profile: u64,
    search_cache: Option<&SearchRuntimeCache>,
) -> Result<Option<EngineReranker>, McpError> {
    let readiness = rmc_runtime::readiness::Readiness {
        snapshot: None,
        snapshot_state: rmc_runtime::readiness::SnapshotState::Fresh,
        embedded_items_for_profile,
        total_eligible_items: embedded_items_for_profile,
        bm25_available: false,
        bm25_state: rmc_runtime::readiness::Bm25State::Missing,
        diagnostics: Vec::new(),
    };
    let dir_path = Path::new(".");
    let root = rmc_workspace_fs::WorkspaceRoot::open(dir_path)
        .map_err(|error| McpError::invalid_params(error.to_string(), None))?
        .handle();
    resolve_codemap_reranker_with_cache(
        policy,
        RerankerContext {
            backend,
            root: &root,
            dir_path,
            readiness: &readiness,
            search_cache,
            prompt: has_prompt.then_some("test prompt"),
            query_cache: None,
            allow_full_embed,
        },
        None,
    )
}

#[tokio::test]
async fn build_codemap_requires_prompt_or_seeds() {
    let locks = graph_runtime().workspace_locks().clone();
    let err = run_codemap(
        "unused-workspace",
        CodemapArgs::default(),
        graph_runtime(),
        &locks,
    )
    .await
    .expect_err("missing prompt and seeds should reject");
    let msg = err.message.as_ref();
    assert!(
        msg.contains("task_prompt") && msg.contains("seed_qualified_names"),
        "{msg}"
    );
}

#[test]
fn build_codemap_rejects_bad_format_while_parsing() {
    let parse = |format: &str| {
        serde_json::from_value::<crate::params::BuildCodemapParams>(serde_json::json!({
            "workspace": "unused-workspace",
            "task_prompt": "anything",
            "format": format
        }))
    };
    let msg = parse("concise")
        .expect_err("unknown format should reject")
        .to_string();
    assert!(msg.contains("unknown format `concise`"), "{msg}");
    for option in ["json", "mermaid", "outline", "all"] {
        assert!(msg.contains(option), "missing option `{option}`: {msg}");
    }
    let parsed = parse(" Outline ").expect("known format should parse");
    assert_eq!(parsed.format, Some(crate::params::CodemapFormat::Outline));
}

#[tokio::test]
async fn build_codemap_rejects_bad_embedding_policy() {
    let locks = graph_runtime().workspace_locks().clone();
    let args = CodemapArgs {
        task_prompt: Some("anything"),
        embedding_policy: Some("turbo"),
        ..CodemapArgs::default()
    };
    let err = run_codemap("unused-workspace", args, graph_runtime(), &locks)
        .await
        .expect_err("unknown embedding_policy should reject");
    assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    let msg = err.message.as_ref();
    for valid in ["no_rerank", "cached_only", "compute_missing"] {
        assert!(msg.contains(valid), "missing policy `{valid}`: {msg}");
    }
}

#[test]
fn build_codemap_named_seed_reranker_uses_requested_embedding_profile() {
    let backend = EmbeddingBackend::from_profile_name("local-gpu-small").unwrap();
    if EmbeddingGenerator::with_backend(backend.clone()).is_err() {
        return;
    }
    let reranker = resolve_fresh_reranker(
        EmbeddingPolicy::UseCachedOnly,
        Some(&backend),
        true,
        Some(true),
        1,
        None,
    )
    .expect("built-in embedding profile should resolve")
    .expect("cached_only with prompt and cached items should create a reranker");

    assert_eq!(reranker.backend.profile.name(), "local-gpu-small");
    assert!(reranker.generator.is_some());
    assert!(matches!(
        reranker.missing_policy,
        rmc_graph_similarity::MissingPolicy::CachedOnly
    ));
}

#[test]
fn codemap_embedding_policies_enforce_knn_and_reranker_gating() {
    assert!(codemap_knn_missing_policy(EmbeddingPolicy::NoRerank, Some(true)).is_none());
    for allow in [None, Some(false), Some(true)] {
        assert!(matches!(
            codemap_knn_missing_policy(EmbeddingPolicy::UseCachedOnly, allow),
            Some(MissingPolicy::CachedOnly)
        ));
    }
    assert!(matches!(
        codemap_knn_missing_policy(EmbeddingPolicy::ComputeMissing, None),
        Some(MissingPolicy::Auto { max_missing })
            if max_missing == rmc_runtime::readiness::MAX_AUTO_EMBED
    ));
    assert!(matches!(
        codemap_knn_missing_policy(EmbeddingPolicy::ComputeMissing, Some(true)),
        Some(MissingPolicy::ComputeAll)
    ));

    let cache = SearchRuntimeCache::new();
    let remote = EmbeddingBackend::from_profile_name("openrouter-qwen3-8b").unwrap();
    assert!(
        resolve_fresh_reranker(
            EmbeddingPolicy::NoRerank,
            None,
            true,
            Some(true),
            5,
            Some(&cache),
        )
        .expect("no_rerank should not resolve a reranker")
        .is_none()
    );
    assert!(
        resolve_fresh_reranker(
            EmbeddingPolicy::UseCachedOnly,
            Some(&remote),
            true,
            Some(true),
            0,
            Some(&cache),
        )
        .expect("empty cached_only should skip generator load")
        .is_none()
    );
    let no_prompt_rr = resolve_fresh_reranker(
        EmbeddingPolicy::UseCachedOnly,
        Some(&remote),
        false,
        Some(true),
        1,
        Some(&cache),
    )
    .expect("cached_only without prompt should succeed offline")
    .expect("cached_only with cached items should return reranker");
    assert!(no_prompt_rr.generator.is_none());
    assert!(matches!(
        no_prompt_rr.missing_policy,
        MissingPolicy::CachedOnly
    ));
    assert!(cache.is_empty(), "{:?}", cache.status());
}

#[tokio::test]
async fn build_codemap_waits_for_workspace_lock_before_search_cache_use() {
    let (_temp, root) = test_tempdir("codemap-lock");
    let locks = graph_runtime().workspace_locks().clone();
    let guard = locks.lock_exclusive(&root).await.unwrap();
    let call_locks = locks.clone();
    let call_runtime = crate::test_support::test_runtime();
    let directory = root.display().to_string();

    let task = tokio::spawn(async move {
        let args = CodemapArgs {
            task_prompt: Some("anything"),
            ..CodemapArgs::default()
        };
        run_codemap(&directory, args, &call_runtime, &call_locks).await
    });

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(
        !task.is_finished(),
        "codemap search seeding should participate in workspace lifecycle locks"
    );
    task.abort();
    drop(guard);
}

#[tokio::test]
async fn cold_build_codemap_auto_builds_and_guards_inputs_and_journal() {
    let _deny = rmc_runtime::deny_processes_for_test();
    let (_temp, base) = test_tempdir("codemap-cold");
    let (ws, units) = (base.join("ws"), base.join("units.json"));
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/lib.rs"), "pub fn mapped_fn() -> u32 { 9 }\n").unwrap();
    write_single_unit_inputs(&ws, &units);

    let seeds = vec!["cm_fixture::mapped_fn".to_string()];
    let directory = ws.display().to_string();
    let seeded_args = || CodemapArgs {
        seed_qualified_names: Some(&seeds),
        ..CodemapArgs::default()
    };

    // 1. Missing UnitInputs returns SetupRequired naming rmc-input-capture.
    let unconfigured = standalone_runtime(&base.join("art-unconfigured"), None);
    let missing_json = run_json(&directory, seeded_args(), &unconfigured).await;
    assert_eq!(missing_json["status"], "requires_setup", "{missing_json}");
    assert_eq!(missing_json["setup_action"], "capture_unit_inputs");
    assert!(
        missing_json["diagnostics"][0]["capture_command"]
            .as_str()
            .is_some_and(|cmd| cmd.contains("rmc-input-capture")),
        "{missing_json}"
    );

    // 2. Pending `.rmc-journal` refuses cold build_codemap cleanly.
    let journal_art = base.join("art-journal");
    let journal_rt = standalone_runtime(&journal_art, Some(units.clone()));
    let admitted = journal_rt.admit_workspace(&ws).unwrap();
    let journal_dir = journal_art.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        admitted.identity().device(),
        admitted.identity().inode()
    ));
    std::fs::create_dir_all(&journal_dir).unwrap();
    std::fs::write(journal_dir.join("journal"), "rmc-journal v3\n").unwrap();
    let journal_json = run_json(&directory, seeded_args(), &journal_rt).await;
    assert_eq!(
        journal_json["status"], "recovery_required",
        "{journal_json}"
    );

    // 3. Competing edit lease triggers Busy refusal with exact token_cost.
    let runtime = standalone_runtime(&base.join("artifacts"), Some(units));
    let busy_ws = runtime.admit_workspace(&ws).unwrap();
    let held_lease =
        rmc_graph_store::WorkspaceEditLease::acquire(runtime.artifact_root(), &busy_ws).unwrap();
    let busy_json = run_json(&directory, seeded_args(), &runtime).await;
    drop(held_lease);
    assert_eq!(busy_json["status"], "busy", "{busy_json}");

    // 4. Valid UnitInputs: cold build_codemap auto-builds process-free and
    //    emits token_cost across json, all, mermaid, and outline formats.
    let ok_json = run_json(&directory, seeded_args(), &runtime).await;
    assert!(
        ok_json["nodes"].as_array().is_some_and(|nodes| nodes
            .iter()
            .any(|n| n["qualified_name"] == "cm_fixture::mapped_fn")),
        "{ok_json}"
    );
    let all_args = CodemapArgs {
        format: Some(CodemapFormat::All),
        ..seeded_args()
    };
    let all_res = run_codemap(&directory, all_args, &runtime, runtime.workspace_locks())
        .await
        .expect("format=all succeeds");
    let (_, all_val) = assert_codemap_wire_blocks(&all_res, 1);
    let _: crate::wire::WireCodemap =
        serde_json::from_value(all_val["json"].clone()).expect("format=all json round-trips");

    let seeds_with_missing = vec![
        "cm_fixture::mapped_fn".to_string(),
        "cm_fixture::missing_fn".to_string(),
    ];
    for (fmt, block_key, text_needle) in [
        (CodemapFormat::Mermaid, "mermaid_block", "flowchart LR\n"),
        (
            CodemapFormat::Outline,
            "outline_block",
            "cm_fixture::mapped_fn",
        ),
    ] {
        let res = run_codemap(
            &directory,
            CodemapArgs {
                seed_qualified_names: Some(&seeds_with_missing),
                format: Some(fmt),
                ..CodemapArgs::default()
            },
            &runtime,
            runtime.workspace_locks(),
        )
        .await
        .expect("text format succeeds");
        let (blocks, meta) = assert_codemap_wire_blocks(&res, 2);
        assert_eq!(meta["format"], fmt.as_str());
        assert_eq!(meta[block_key], 1);
        assert!(meta.get("prompt").is_none(), "{meta}");
        assert_eq!(meta["stats"]["node_count"], 1, "{meta}");
        assert!(
            meta["diagnostics"].as_array().is_some_and(|d| d
                .iter()
                .any(|s| s.as_str().is_some_and(|m| m.contains("missing_fn")))),
            "{meta}"
        );
        assert!(blocks[1].contains(text_needle), "{}", blocks[1]);
    }
}

#[tokio::test]
async fn build_codemap_task_prompt_respects_small_max_nodes_and_admits_bfs_neighbors() {
    let _deny = rmc_runtime::deny_processes_for_test();
    let (_temp, root) = test_tempdir("codemap-prompt-cap");
    let ws = root.join("ws");
    let lib_rs: String = (0..24)
        .map(|i| {
            format!(
                "pub fn locomotion_step_{i:02}() {{ helper_a_{i:02}(); helper_b_{i:02}(); }}\n\
                 pub fn helper_a_{i:02}() {{}}\n\
                 pub fn helper_b_{i:02}() {{}}\n"
            )
        })
        .collect();
    write_static_crate(&ws, "prompt_cap_fixture", &lib_rs);

    let runtime = standalone_runtime(&root.join("artifacts"), None);
    let directory = ws.display().to_string();
    let empty_seeds: [String; 0] = [];
    let cases = [
        (None, 10, 2, true),
        (Some(empty_seeds.as_slice()), 10, 2, true),
        (None, 20, 2, true),
        (None, 10, 0, false),
        (None, 1, 2, false),
    ];

    for (seed_qualified_names, max_nodes, depth, expect_non_seed) in cases {
        let args = CodemapArgs {
            task_prompt: Some("locomotion"),
            seed_qualified_names,
            max_nodes: Some(max_nodes),
            depth: Some(depth),
            ..CodemapArgs::default()
        };
        let body = run_json(&directory, args, &runtime).await;
        let cm: crate::wire::WireCodemap =
            serde_json::from_value(body).expect("codemap json round-trips");
        let max_seeds = if depth == 0 {
            max_nodes
        } else {
            (max_nodes / 2).max(1)
        };
        assert_eq!(cm.stats.seed_count, max_seeds, "depth={depth}");
        assert_eq!(cm.nodes.iter().filter(|n| n.is_seed).count(), max_seeds);
        assert!(cm.nodes.len() <= max_nodes, "nodes={}", cm.nodes.len());
        assert_eq!(cm.stats.node_count, cm.nodes.len());
        assert_eq!(cm.nodes.iter().any(|n| !n.is_seed), expect_non_seed);
        assert_eq!(!cm.edges.is_empty(), expect_non_seed);
    }
}

#[test]
fn merge_seed_scores_deduplicates_copies_and_boosts_agreement() {
    let (rep_a, copy_a, rep_b) = (
        NodeId::from_raw_bytes([0x11; 32]),
        NodeId::from_raw_bytes([0x12; 32]),
        NodeId::from_raw_bytes([0x22; 32]),
    );
    let bm25 = HashMap::from([(rep_a, 4.0), (copy_a, 8.0), (rep_b, 4.0)]);
    let knn = HashMap::from([(copy_a, 0.9), (rep_b, 0.45)]);
    let merged = merge_seed_scores(bm25, knn, |id| if id == copy_a { rep_a } else { id });
    assert_eq!(merged, vec![(rep_a, 2.0), (rep_b, 1.0)]);
}

#[tokio::test]
async fn build_codemap_excludes_cfg_test_by_default_and_opts_in() {
    let _deny = rmc_runtime::deny_processes_for_test();
    let (_temp, root) = test_tempdir("codemap-include-tests");
    let ws = root.join("ws");
    write_static_crate(&ws, "cfg_test_fixture", &cfg_test_heavy_lib_rs());
    // Uncompiled `.rs` file indexed by BM25 but absent from snapshot SourceFileFacts.
    std::fs::write(ws.join("src/windows_only.rs"), "pub fn slope_win() {}\n").unwrap();

    let rt = standalone_runtime(&root.join("artifacts"), None);
    let dir = ws.display().to_string();
    let prompt_args = |include_tests| CodemapArgs {
        task_prompt: Some("slope"),
        max_nodes: Some(10),
        depth: Some(1),
        include_tests,
        ..CodemapArgs::default()
    };

    let def = run_typed(&dir, prompt_args(None), &rt).await;
    assert!(
        def.nodes
            .iter()
            .any(|n| n.qualified_name == "cfg_test_fixture::slope_walk")
    );
    assert!(
        def.nodes
            .iter()
            .all(|n| !n.qualified_name.contains("::tests::"))
    );

    let opt_in = run_typed(&dir, prompt_args(Some(true)), &rt).await;
    assert!(
        opt_in
            .nodes
            .iter()
            .any(|n| n.qualified_name.contains("::tests::"))
    );

    let seed = vec!["cfg_test_fixture::tests::slope_test_00".to_string()];
    let explicit = run_typed(
        &dir,
        CodemapArgs {
            seed_qualified_names: Some(&seed),
            depth: Some(1),
            ..CodemapArgs::default()
        },
        &rt,
    )
    .await;
    let has = |qn| explicit.nodes.iter().any(|n| n.qualified_name == qn);
    assert!(has("cfg_test_fixture::tests::slope_test_00"));
    assert!(has("cfg_test_fixture::slope_walk"));
    assert!(!has("cfg_test_fixture::tests::slope_test_helper"));

    // Prove BM25 skips NotFound on uncompiled files, expands past 60, and propagates bad paths.
    let slope_walk_prefix = def
        .nodes
        .iter()
        .find(|n| n.qualified_name == "cfg_test_fixture::slope_walk")
        .unwrap()
        .id
        .clone();
    with_workspace_snapshot(&rt, &ws, move |snap| {
        let hits = flooded_test_then_prod_seed_hits();
        let fetch = |w: usize| {
            Ok::<Vec<_>, std::convert::Infallible>(hits.iter().take(w).cloned().collect())
        };
        let default_filter = rmc_graph_codemap::CodemapOptions::default().role_filter();
        let res = resolve_bm25_seed_scores_adaptive(snap, 20, default_filter, fetch).unwrap();
        assert!(res.over_fetch.window > 60, "{:?}", res.over_fetch);
        assert_eq!(res.excluded_count, 65);
        let keys: Vec<NodeId> = res.scores.keys().copied().collect();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].to_hex().starts_with(&slope_walk_prefix));

        let all =
            resolve_bm25_seed_scores_adaptive(snap, 20, rmc_graph_roles::RoleFilter::ALL, fetch)
                .unwrap();
        assert_eq!(all.over_fetch.window, 60);
        assert_eq!(all.scores.len(), 59);

        let cap = resolve_bm25_seed_scores_adaptive(snap, 20, default_filter, |w| {
            Ok::<_, std::convert::Infallible>(vec![hits[1].clone(); w])
        })
        .unwrap();
        assert!(cap.over_fetch.stopped_at_max);
        assert_eq!(cap.excluded_count, 1);

        let bad = escaping_seed_hit();
        let bad_fetch = |_| Ok::<_, std::convert::Infallible>(bad.clone());
        assert!(resolve_bm25_seed_scores_adaptive(snap, 20, default_filter, bad_fetch).is_err());

        // G11: a read that fails past the first window keeps the seeds read before it and says
        // so, instead of an empty, fully read scan.
        let fails_late = |w: usize| match w {
            0..=60 => Ok(hits.iter().take(w).cloned().collect()),
            _ => Err("the reader failed"),
        };
        let kept = resolve_bm25_seed_scores_adaptive(snap, 20, default_filter, fails_late).unwrap();
        assert_eq!(
            (kept.over_fetch.window, kept.over_fetch.exhausted),
            (60, false)
        );
        // The first window holds only test hits: its resolution (59 excluded items) is kept,
        // not replaced by the empty resolution of a failed read.
        assert_eq!((kept.scores.len(), kept.excluded_count), (0, 59));
        let error = kept.query_error.expect("the failure is reported");
        assert!(error.contains("the reader failed"), "{error}");
    })
    .await;

    // Test-only workspace reports role-filter diagnostic instead of "no search hits resolved".
    let ws_only = root.join("ws-tests-only");
    write_static_crate(&ws_only, "tests_only_fixture", TESTS_ONLY_LIB_RS);
    let empty_cm = run_typed(
        &ws_only.display().to_string(),
        CodemapArgs {
            task_prompt: Some("only_test_alpha"),
            ..CodemapArgs::default()
        },
        &rt,
    )
    .await;
    assert!(empty_cm.nodes.is_empty());
    let diags = empty_cm.diagnostics.join("\n");
    assert!(diags.contains("include_tests=false"), "{diags}");
    assert!(diags.contains("include_tests=true"), "{diags}");
    assert!(!diags.contains("no search hits resolved"), "{diags}");
}

#[tokio::test]
async fn build_codemap_no_rerank_and_cached_only_respect_cache_and_gating() {
    let _deny = rmc_runtime::deny_processes_for_test();
    let (_temp, root) = test_tempdir("codemap-embedding-policies");
    let ws = root.join("ws");
    write_static_crate(
        &ws,
        "policy_fixture",
        "pub fn locomotion_step() { locomotion_helper(); }\npub fn locomotion_helper() {}\n",
    );
    let rt = standalone_runtime(&root.join("artifacts"), None);
    let dir = ws.display().to_string();
    let has =
        |cm: &crate::wire::WireCodemap, qn: &str| cm.nodes.iter().any(|n| n.qualified_name == qn);

    // 1. Default omitted policy and explicit `no_rerank` (with bogus profile)
    //    return BM25 seeds with 0 missing-unit diagnostics and 0 cache entries.
    for (policy, profile, expect_ignored) in [
        (None, None, false),
        (Some("no_rerank"), Some("not-a-real-profile"), true),
    ] {
        let cm = run_typed_raw(
            &dir,
            CodemapArgs {
                task_prompt: Some("locomotion"),
                embedding_policy: policy,
                embedding_profile: profile,
                ..CodemapArgs::default()
            },
            &rt,
        )
        .await;
        assert!(
            has(&cm, "policy_fixture::locomotion_step"),
            "{:?}",
            cm.nodes
        );
        let diags = cm.diagnostics.join("\n");
        assert!(!diags.contains("embedding units missing"), "{diags}");
        assert_eq!(
            diags.contains("embedding_profile `not-a-real-profile` ignored"),
            expect_ignored,
            "{diags}"
        );
        assert!(
            rt.search_cache().is_empty(),
            "{:?}",
            rt.search_cache().status()
        );
    }

    // 2. Empty `cached_only` skips KNN & generator load (even with
    //    `allow_full_embed=true` or OpenRouter without an API key).
    for (profile, expected) in [
        (None, rmc_runtime::defaults::AUTOMATIC_EMBEDDING_PROFILE),
        (Some("openrouter-qwen3-8b"), "openrouter-qwen3-8b"),
    ] {
        let cm = run_typed_raw(
            &dir,
            CodemapArgs {
                task_prompt: Some("locomotion"),
                embedding_policy: Some("cached_only"),
                embedding_profile: profile,
                allow_full_embed: Some(true),
                ..CodemapArgs::default()
            },
            &rt,
        )
        .await;
        assert!(
            has(&cm, "policy_fixture::locomotion_step"),
            "{:?}",
            cm.nodes
        );
        assert!(
            rt.search_cache().is_empty(),
            "{:?}",
            rt.search_cache().status()
        );
        let diags = cm.diagnostics.join("\n");
        assert!(diags.contains("no cached embeddings"), "{diags}");
        assert!(
            diags.contains(&format!("embedding_profile=\"{expected}\"")),
            "{diags}"
        );
        assert!(diags.contains("BM25-only seeding"), "{diags}");
        assert!(!diags.contains("embedding units missing"), "{diags}");
        assert!(
            !diags.contains("no embedding reranker was provided"),
            "{diags}"
        );
    }

    // 3. Empty `cached_only` with explicit seeds also skips generator load.
    let seeds = vec!["policy_fixture::locomotion_step".to_string()];
    let empty_seeded = run_typed_raw(
        &dir,
        CodemapArgs {
            seed_qualified_names: Some(&seeds),
            embedding_policy: Some("cached_only"),
            embedding_profile: Some("openrouter-qwen3-8b"),
            ..CodemapArgs::default()
        },
        &rt,
    )
    .await;
    assert!(
        rt.search_cache().is_empty(),
        "{:?}",
        rt.search_cache().status()
    );
    let diags = empty_seeded.diagnostics.join("\n");
    assert!(diags.contains("no cached embeddings"), "{diags}");
    assert!(
        diags.contains("embedding_profile=\"openrouter-qwen3-8b\""),
        "{diags}"
    );
    assert!(
        !diags.contains("no embedding reranker was provided"),
        "{diags}"
    );

    // 4. Seed 1 of 2 items under `openrouter-qwen3-8b`, then run `cached_only`
    //    with explicit seeds + no prompt + `allow_full_embed=true`: reads the
    //    cached item offline without computing missing rows or caching a gen.
    let remote = EmbeddingBackend::from_profile_name("openrouter-qwen3-8b").unwrap();
    with_workspace_snapshot(&rt, &ws, move |snap| {
        let (nid, node) = snap
            .lookup_by_qualified_name("policy_fixture::locomotion_step")
            .unwrap()
            .expect("locomotion_step node");
        let rtxn = snap.read_txn().unwrap();
        let ctx = rmc_graph_similarity::EmbeddingRenderContext::from_snapshot(snap, &remote);
        let records: Vec<_> = ctx
            .embedding_inputs(&rtxn, &node)
            .unwrap()
            .into_iter()
            .map(|input| {
                (
                    nid,
                    EmbeddingRecord {
                        input_hash: input.input_hash,
                        embedder_version: remote.identity(),
                        input_policy_version: INPUT_POLICY_VERSION,
                        unit_kind: input.unit_kind,
                        unit_ordinal: input.unit_ordinal,
                        split_part: input.split_part,
                        split_total: input.split_total,
                        truncated: input.truncated,
                        vector: vec![0.1; remote.dim()],
                        generated_at_unix: 0,
                    },
                )
            })
            .collect();
        drop(rtxn);
        snap.write_embeddings(&records).unwrap();
    })
    .await;

    let seeded = run_typed_raw(
        &dir,
        CodemapArgs {
            seed_qualified_names: Some(&seeds),
            depth: Some(1),
            embedding_policy: Some("cached_only"),
            embedding_profile: Some("openrouter-qwen3-8b"),
            allow_full_embed: Some(true),
            ..CodemapArgs::default()
        },
        &rt,
    )
    .await;
    assert!(
        has(&seeded, "policy_fixture::locomotion_step"),
        "{:?}",
        seeded.nodes
    );
    assert!(
        has(&seeded, "policy_fixture::locomotion_helper"),
        "{:?}",
        seeded.nodes
    );
    assert_eq!(seeded.stats.embedded_nodes, 1, "{:?}", seeded.stats);
    assert_eq!(seeded.stats.embeddings_computed, 0, "{:?}", seeded.stats);
    assert!(
        rt.search_cache().is_empty(),
        "{:?}",
        rt.search_cache().status()
    );
    assert!(seeded.diagnostics.is_empty(), "{:?}", seeded.diagnostics);
}

#[test]
fn issue_35_build_codemap_cached_only_uses_query_cache_offline_and_dedups_online() {
    use rmc_graph_similarity::QueryVectorCache;
    use rmc_tools_test_support::on_point_fixture::{MockOpenRouter, VOYAGE_PROFILE};
    use rmc_tools_test_support::{EnvVarGuard, OfflineOpenRouterGuard};

    let _deny = rmc_runtime::deny_processes_for_test();
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let (_temp, root) = test_tempdir("codemap-issue-35");
    let ws = root.join("ws");
    write_static_crate(
        &ws,
        "issue35_fixture",
        "pub fn locomotion_step() { locomotion_helper(); }\npub fn locomotion_helper() {}\n",
    );
    let rt = standalone_runtime(&root.join("artifacts"), None);
    let dir = ws.display().to_string();

    // Auto-build the fresh snapshot first with `no_rerank`.
    let _ = tokio.block_on(run_typed(
        &dir,
        CodemapArgs {
            task_prompt: Some("locomotion"),
            ..CodemapArgs::default()
        },
        &rt,
    ));

    // Seed cached item embeddings for both functions under `VOYAGE_PROFILE` and a cached
    // query vector in `ArtifactQueryVectors` ($0 spend).
    let remote = EmbeddingBackend::from_profile_name(VOYAGE_PROFILE).unwrap();
    let dim = remote.dim();
    let remote_for_snap = remote.clone();
    tokio.block_on(with_workspace_snapshot(&rt, &ws, move |snap| {
        let rtxn = snap.read_txn().unwrap();
        let ctx =
            rmc_graph_similarity::EmbeddingRenderContext::from_snapshot(snap, &remote_for_snap);
        let mut records = Vec::new();
        for (idx, qn) in [
            "issue35_fixture::locomotion_step",
            "issue35_fixture::locomotion_helper",
        ]
        .into_iter()
        .enumerate()
        {
            let (nid, node) = snap.lookup_by_qualified_name(qn).unwrap().expect(qn);
            let mut vec = vec![0.0_f32; dim];
            vec[idx] = 1.0;
            for input in ctx.embedding_inputs(&rtxn, &node).unwrap() {
                records.push((
                    nid,
                    EmbeddingRecord {
                        input_hash: input.input_hash,
                        embedder_version: remote_for_snap.identity(),
                        input_policy_version: INPUT_POLICY_VERSION,
                        unit_kind: input.unit_kind,
                        unit_ordinal: input.unit_ordinal,
                        split_part: input.split_part,
                        split_total: input.split_total,
                        truncated: input.truncated,
                        vector: vec.clone(),
                        generated_at_unix: 0,
                    },
                ));
            }
        }
        drop(rtxn);
        snap.write_embeddings(&records).unwrap();
    }));

    let mut qvec = vec![0.0_f32; dim];
    qvec[1] = 1.0;
    let query_cache = rmc_runtime::ArtifactQueryVectors::new(rt.artifact_root().clone());
    query_cache.store(&remote.identity(), "locomotion", &qvec);

    // 1. Completely offline: unset API key + unreachable URL; both prompt-only and explicit-seed
    //    `cached_only` builds succeed without constructing an OpenRouter generator.
    {
        let _offline = OfflineOpenRouterGuard::new();

        let prompt_cm = tokio.block_on(run_typed_raw(
            &dir,
            CodemapArgs {
                task_prompt: Some("locomotion"),
                embedding_policy: Some("cached_only"),
                embedding_profile: Some(VOYAGE_PROFILE),
                ..CodemapArgs::default()
            },
            &rt,
        ));
        assert_eq!(prompt_cm.stats.embedded_nodes, 2, "{:?}", prompt_cm.stats);
        assert_eq!(prompt_cm.stats.embeddings_computed, 0);
        assert!(
            rt.search_cache().is_empty(),
            "{:?}",
            rt.search_cache().status()
        );

        let seeds = vec!["issue35_fixture::locomotion_step".to_owned()];
        let seeded_cm = tokio.block_on(run_typed_raw(
            &dir,
            CodemapArgs {
                task_prompt: Some("locomotion"),
                seed_qualified_names: Some(&seeds),
                depth: Some(1),
                embedding_policy: Some("cached_only"),
                embedding_profile: Some(VOYAGE_PROFILE),
                ..CodemapArgs::default()
            },
            &rt,
        ));
        assert_eq!(seeded_cm.stats.embedded_nodes, 2, "{:?}", seeded_cm.stats);
        assert_eq!(seeded_cm.stats.embeddings_computed, 0);
        assert!(
            rt.search_cache().is_empty(),
            "{:?}",
            rt.search_cache().status()
        );

        // Exact Issue 35 audit shape: dummy API key + unreachable URL with cached query vector.
        let _dummy_key = EnvVarGuard::set("OPENROUTER_API_KEY", "offline-dummy-key");
        let dummy_cm = tokio.block_on(run_typed_raw(
            &dir,
            CodemapArgs {
                task_prompt: Some("locomotion"),
                embedding_policy: Some("cached_only"),
                embedding_profile: Some(VOYAGE_PROFILE),
                ..CodemapArgs::default()
            },
            &rt,
        ));
        assert_eq!(dummy_cm.stats.embedded_nodes, 2, "{:?}", dummy_cm.stats);
        assert!(
            rt.search_cache().is_empty(),
            "{:?}",
            rt.search_cache().status()
        );
        drop(_dummy_key);

        // Uncached prompt with API key unset fails cleanly without HTTP.
        let uncached_err = tokio
            .block_on(run_codemap(
                &dir,
                CodemapArgs {
                    task_prompt: Some("never cached query"),
                    embedding_policy: Some("cached_only"),
                    embedding_profile: Some(VOYAGE_PROFILE),
                    search_cache: Some(rt.search_cache()),
                    ..CodemapArgs::default()
                },
                &rt,
                rt.workspace_locks(),
            ))
            .expect_err("uncached prompt without API key must fail cleanly");
        assert!(
            uncached_err
                .message
                .contains("Failed to initialize embedding generator"),
            "{uncached_err:?}"
        );
    }

    // 2. Online uncached prompt: `run_codemap_knn_leg` + `EngineReranker` issue exactly 1 HTTP
    //    request total, and a second call for the same prompt issues 0 additional requests.
    {
        let mock = MockOpenRouter::start();
        let online_args = || CodemapArgs {
            task_prompt: Some("fresh online locomotion prompt"),
            embedding_policy: Some("cached_only"),
            embedding_profile: Some(VOYAGE_PROFILE),
            ..CodemapArgs::default()
        };
        let first = tokio.block_on(run_typed_raw(&dir, online_args(), &rt));
        assert_eq!(first.stats.embedded_nodes, 2, "{:?}", first.stats);
        assert_eq!(
            mock.requests(),
            1,
            "KNN leg + EngineReranker must share 1 query embedding request"
        );
        let second = tokio.block_on(run_typed_raw(&dir, online_args(), &rt));
        assert_eq!(second.stats.embedded_nodes, 2, "{:?}", second.stats);
        assert_eq!(
            mock.requests(),
            1,
            "2nd build_codemap for same prompt must reuse ArtifactQueryVectors"
        );
    }
}
