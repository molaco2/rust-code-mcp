//! Crate-local test harness and fixture builders for `rmc-tools-codemap`.

use std::path::Path;

use rmc_runtime::{RuntimeState, SearchRuntimeCache};
use rmcp::{ErrorData as McpError, model::CallToolResult};

pub(crate) use rmc_tools_test_support::*;

use crate::codemap::handle_build_codemap;
use crate::params::CodemapFormat;

#[derive(Default)]
pub(crate) struct CodemapArgs<'a> {
    pub(crate) task_prompt: Option<&'a str>,
    pub(crate) embedding_profile: Option<&'a str>,
    pub(crate) seed_qualified_names: Option<&'a [String]>,
    pub(crate) max_nodes: Option<usize>,
    pub(crate) depth: Option<u8>,
    pub(crate) embedding_policy: Option<&'a str>,
    pub(crate) format: Option<CodemapFormat>,
    pub(crate) include_tests: Option<bool>,
    pub(crate) allow_full_embed: Option<bool>,
    pub(crate) search_cache: Option<&'a SearchRuntimeCache>,
}

pub(crate) async fn run_codemap(
    directory: &str,
    args: CodemapArgs<'_>,
    runtime: &RuntimeState,
    locks: &rmc_runtime::WorkspaceLockRegistry,
) -> Result<CallToolResult, McpError> {
    handle_build_codemap(
        directory,
        args.task_prompt,
        args.embedding_profile,
        args.seed_qualified_names,
        args.max_nodes,
        args.depth,
        None,
        args.embedding_policy,
        args.format,
        None,
        args.include_tests,
        args.allow_full_embed,
        runtime,
        locks,
        args.search_cache,
    )
    .await
}

pub(crate) fn sample_codemap(prompt: &str) -> rmc_graph_codemap::Codemap {
    let id = "11".repeat(32);
    serde_json::from_value(serde_json::json!({
        "prompt": prompt,
        "snapshot_id": "snap-42",
        "generated_at_unix": 1_700_000_000_u64,
        "seeds": [id],
        "nodes": [{
            "id": id,
            "qualified_name": "demo::entry",
            "kind": "Item",
            "item_kind": "Function",
            "file": "src/lib.rs",
            "span": [0, 20],
            "line": 1,
            "relevance": 1.0,
            "is_seed": true,
            "snippet": null
        }],
        "edges": [],
        "hierarchy": {
            "qualified_name": "<workspace>",
            "display_name": "workspace",
            "kind": "Workspace",
            "children": []
        },
        "stats": {
            "seed_count": 1,
            "node_count": 1,
            "edge_count": 0,
            "embedded_nodes": 0,
            "embeddings_computed": 0,
            "total_ms": 2
        },
        "diagnostics": ["unresolved seed `demo::missing`"]
    }))
    .expect("sample codemap")
}

pub(crate) fn assert_codemap_wire_blocks(
    res: &CallToolResult,
    expected_blocks: usize,
) -> (Vec<String>, serde_json::Value) {
    let blocks: Vec<String> = res
        .content
        .iter()
        .map(|block| block.as_text().expect("text content block").text.clone())
        .collect();
    assert_eq!(blocks.len(), expected_blocks, "{blocks:#?}");
    let total_bytes: usize = blocks.iter().map(String::len).sum();
    let json: serde_json::Value = serde_json::from_str(&blocks[0]).expect("valid block 0 JSON");
    assert_eq!(
        json["token_cost"].as_u64(),
        Some(total_bytes.div_ceil(4) as u64),
        "token_cost mismatch for {total_bytes} wire bytes: {json}"
    );
    (blocks, json)
}

pub(crate) async fn run_json(
    directory: &str,
    mut args: CodemapArgs<'_>,
    rt: &RuntimeState,
) -> serde_json::Value {
    args.embedding_policy.get_or_insert("no_rerank");
    args.format = Some(CodemapFormat::Json);
    args.search_cache = Some(rt.search_cache());
    let res = run_codemap(directory, args, rt, rt.workspace_locks())
        .await
        .expect("codemap json call succeeds");
    assert_codemap_wire_blocks(&res, 1).1
}

pub(crate) async fn run_typed(
    directory: &str,
    args: CodemapArgs<'_>,
    rt: &RuntimeState,
) -> crate::wire::WireCodemap {
    serde_json::from_value(run_json(directory, args, rt).await).expect("codemap json round-trips")
}

/// Like [`run_typed`], preserving `args.embedding_policy` verbatim so `None`
/// exercises the tool's real default instead of forcing `"no_rerank"`.
pub(crate) async fn run_typed_raw(
    directory: &str,
    mut args: CodemapArgs<'_>,
    rt: &RuntimeState,
) -> crate::wire::WireCodemap {
    args.format = Some(CodemapFormat::Json);
    args.search_cache = Some(rt.search_cache());
    let res = run_codemap(directory, args, rt, rt.workspace_locks())
        .await
        .expect("codemap json call succeeds");
    serde_json::from_str(&first_text(&res)).expect("codemap json round-trips")
}

pub(crate) fn write_static_crate(ws: &Path, name: &str, lib_rs: &str) {
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!(
            "[workspace]\n[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"
        ),
    )
    .unwrap();
    std::fs::write(
        ws.join("Cargo.lock"),
        format!("version = 4\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
    )
    .unwrap();
    std::fs::write(ws.join("src/lib.rs"), lib_rs).unwrap();
}

/// Source containing two production functions and 65 `#[cfg(test)]` tests that
/// outnumber `top_k_seeds * 3` (60) for the query `"slope"`.
pub(crate) fn cfg_test_heavy_lib_rs() -> String {
    let mut lib_rs = String::from(
        "pub fn slope_walk() { slope_helper(); }\n\
         pub fn slope_helper() {}\n\
         #[cfg(test)]\n\
         mod tests {\n\
         fn slope_test_helper() {}\n",
    );
    for i in 0..65 {
        lib_rs.push_str(&format!(
            "#[test]\n\
             fn slope_test_{i:02}() {{ \
                 let _slope_a = {i}; \
                 let _slope_b = {i}; \
                 slope_test_helper(); \
                 super::slope_walk(); \
             }}\n"
        ));
    }
    lib_rs.push_str("}\n");
    lib_rs
}

/// 1 uncompiled `.rs` hit (`NotFound`), 65 `#[cfg(test)]` hits, then one
/// production hit (`slope_walk` on line 1) so the initial BM25 window (`60`)
/// contains zero admitted items and exercises `NotFound` skipping.
pub(crate) fn flooded_test_then_prod_seed_hits() -> Vec<rmc_graph_codemap::SeedHit> {
    let mut hits = vec![rmc_graph_codemap::SeedHit {
        file_path: std::path::PathBuf::from("src/windows_only.rs"),
        line_start: 1,
        line_end: 1,
        score: 200.0,
    }];
    hits.extend((0..65).map(|i| {
        let line = 7 + (i as u32) * 2;
        rmc_graph_codemap::SeedHit {
            file_path: std::path::PathBuf::from("src/lib.rs"),
            line_start: line,
            line_end: line,
            score: 100.0 - i as f32,
        }
    }));
    hits.push(rmc_graph_codemap::SeedHit {
        file_path: std::path::PathBuf::from("src/lib.rs"),
        line_start: 1,
        line_end: 1,
        score: 1.0,
    });
    hits
}

/// Workspace-escaping `SeedHit` that must propagate an `InvalidInput` error.
pub(crate) fn escaping_seed_hit() -> Vec<rmc_graph_codemap::SeedHit> {
    vec![rmc_graph_codemap::SeedHit {
        file_path: std::path::PathBuf::from("../outside.rs"),
        line_start: 1,
        line_end: 1,
        score: 1.0,
    }]
}

/// Source containing only a `#[cfg(test)]` function for zero-non-test diagnostics.
pub(crate) const TESTS_ONLY_LIB_RS: &str =
    "#[cfg(test)]\nmod tests {\n#[test]\nfn only_test_alpha() {}\n}\n";

/// Open the current published `OpenedSnapshot` for `ws` under a read guard and run `f`.
pub(crate) async fn with_workspace_snapshot<R: Send + 'static>(
    rt: &RuntimeState,
    ws: &Path,
    f: impl FnOnce(&rmc_graph_store::OpenedSnapshot) -> R + Send + 'static,
) -> R {
    let lock = rt
        .workspace_locks()
        .lock_shared(ws)
        .await
        .expect("read lock");
    let rt_owned = rt.clone();
    lock.run_read(move |guard| async move {
        let backend = rmc_runtime::defaults::automatic_embedding_backend();
        let evidence = rmc_runtime::readiness::ReadinessEvidence::observe(
            &rt_owned,
            &guard,
            rmc_runtime::readiness::SessionSource::Observe,
            None,
        )
        .expect("observe readiness");
        let read = rmc_runtime::readiness::SnapshotRead::new(&guard, evidence).expect("snap read");
        let readiness = read.assess(&backend);
        f(readiness.snapshot.expect("published snapshot"))
    })
    .await
    .expect("run_read")
}
