// rmc-boundary: test-tooling
//! Exhaustive `workspace` tool benchmark cases (all 7 actions & options).

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::fixtures::WorkspaceFixtures;
use crate::proc_metrics::{CaseReport, SlaTier, TokenGuard};
use crate::stdio_client::{CaseSpec, ProfiledServer, ServerLaunch, timeout_case_report};

/// Run pure cold `workspace(action="prepare")` cases during Phase 1 setup.
pub fn run_prepare_cold_cases(
    server: &mut ProfiledServer,
    tier: &str,
    workspace: &str,
) -> Result<Vec<CaseReport>> {
    let mut reports = Vec::new();
    let long_timeout = Duration::from_secs(300);

    let (mut hg, hg_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "workspace.prepare.hypergraph_cold",
        tool: "workspace",
        arguments: json!({
            "workspace": workspace,
            "action": "prepare",
            "target": "hypergraph"
        }),
        sla_tier: SlaTier::Tier4ColdBuild,
        token_guard: TokenGuard::OptInLarge,
        warm_iters: 0,
        timeout: long_timeout,
        note: Some("cold full hypergraph build on empty isolated artifact root".to_owned()),
    })?;
    if let Some(detail) = format_prepare_outcome(hg_payload.as_ref()) {
        hg.note = Some(format!("cold full hypergraph build ({detail})"));
    }
    reports.push(hg);

    let (bm25, _) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "workspace.prepare.bm25_cold",
        tool: "workspace",
        arguments: json!({
            "workspace": workspace,
            "action": "prepare",
            "target": "bm25"
        }),
        sla_tier: SlaTier::Tier3Heavy,
        token_guard: TokenGuard::OptInLarge,
        warm_iters: 0,
        timeout: long_timeout,
        note: Some("cold BM25 index build on empty isolated artifact root".to_owned()),
    })?;
    reports.push(bm25);

    let (bm25_force, _) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "workspace.prepare.bm25_force_rebuild",
        tool: "workspace",
        arguments: json!({
            "workspace": workspace,
            "action": "prepare",
            "target": "bm25",
            "force_rebuild": true
        }),
        sla_tier: SlaTier::Tier3Heavy,
        token_guard: TokenGuard::OptInLarge,
        warm_iters: 0,
        timeout: long_timeout,
        note: Some("forced full BM25 rebuild".to_owned()),
    })?;
    reports.push(bm25_force);

    Ok(reports)
}

/// Run read-only `workspace` actions (`files`, `read`, `search`, `instructions`, `status`, warm `prepare`).
pub fn run_workspace_read_cases(
    server: &mut ProfiledServer,
    tier: &str,
    fx: &WorkspaceFixtures,
    warm_iters: usize,
) -> Result<Vec<CaseReport>> {
    let ws = &fx.workspace;
    let timeout = Duration::from_secs(60);

    let specs: Vec<(&str, Value, SlaTier, TokenGuard)> = vec![
        (
            "workspace.files.root",
            json!({ "workspace": ws, "action": "files" }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.files.root_full",
            json!({ "workspace": ws, "action": "files", "view": "full" }),
            SlaTier::Tier1Point,
            TokenGuard::OptInLarge,
        ),
        (
            "workspace.files.nested_path",
            json!({ "workspace": ws, "action": "files", "path": fx.sample_dir }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.files.entry_type_file",
            json!({ "workspace": ws, "action": "files", "entry_type": "file" }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.files.entry_type_directory",
            json!({ "workspace": ws, "action": "files", "entry_type": "directory" }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.files.extensions_rs",
            json!({ "workspace": ws, "action": "files", "extensions": ["rs"] }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.files.path_contains",
            json!({ "workspace": ws, "action": "files", "path_contains": "src" }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.files.max_depth_2",
            json!({ "workspace": ws, "action": "files", "max_depth": 2 }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.files.paged",
            json!({ "workspace": ws, "action": "files", "offset": 5, "limit": 20 }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.read.default_rangeless",
            json!({ "workspace": ws, "action": "read", "path": fx.sample_file }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.read.lines_explicit",
            json!({
                "workspace": ws,
                "action": "read",
                "path": fx.sample_file,
                "range": { "mode": "lines", "start_line": 1, "end_line": 50 }
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.read.lines_explicit_full",
            json!({
                "workspace": ws,
                "action": "read",
                "path": fx.sample_file,
                "range": { "mode": "lines", "start_line": 1, "end_line": 50 },
                "view": "full"
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.read.lines_no_numbers",
            json!({
                "workspace": ws,
                "action": "read",
                "path": fx.sample_file,
                "range": { "mode": "lines", "start_line": 1, "end_line": 50 },
                "line_numbers": false
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.read.bytes_mode",
            json!({
                "workspace": ws,
                "action": "read",
                "path": fx.sample_file,
                "range": { "mode": "bytes", "offset": 0, "length": 1024 },
                "utf8": "lossy"
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.read.max_bytes_lossy",
            json!({
                "workspace": ws,
                "action": "read",
                "path": fx.sample_file,
                "max_bytes": 4096,
                "utf8": "lossy"
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.search.literal",
            json!({
                "workspace": ws,
                "action": "search",
                "query": "pub fn ",
                "mode": "literal"
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.search.literal_ci",
            json!({
                "workspace": ws,
                "action": "search",
                "query": "pub struct",
                "mode": "literal",
                "case_sensitive": false
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.search.regex",
            json!({
                "workspace": ws,
                "action": "search",
                "query": "pub\\s+(async\\s+)?fn\\s+\\w+",
                "mode": "regex"
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.search.filtered_capped",
            json!({
                "workspace": ws,
                "action": "search",
                "query": "impl",
                "extensions": ["rs"],
                "path_contains": "src",
                "max_files": 200,
                "max_total_bytes": 4_194_304,
                "max_file_bytes": 262_144,
                "offset": 0,
                "limit": 25,
                "preview_bytes": 120
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.search.scoped_path",
            json!({
                "workspace": ws,
                "action": "search",
                "path": fx.sample_dir,
                "query": "pub fn ",
                "mode": "literal",
                "limit": 50
            }),
            SlaTier::Tier2Scan,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.instructions.root",
            json!({ "workspace": ws, "action": "instructions" }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.instructions.deep",
            json!({
                "workspace": ws,
                "action": "instructions",
                "target_path": fx.sample_file
            }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.status.global_compact",
            json!({ "action": "status", "view": "compact" }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.status.global_full",
            json!({ "action": "status", "view": "full" }),
            SlaTier::Tier1Point,
            TokenGuard::OptInLarge,
        ),
        (
            "workspace.status.workspace_compact",
            json!({ "workspace": ws, "action": "status", "view": "compact" }),
            SlaTier::Tier1Point,
            TokenGuard::LeanDefault,
        ),
        (
            "workspace.status.workspace_full_profile",
            json!({
                "workspace": ws,
                "action": "status",
                "view": "full",
                "embedding_profile": fx.embedding_profile
            }),
            SlaTier::Tier1Point,
            TokenGuard::OptInLarge,
        ),
    ];

    let mut reports = Vec::with_capacity(specs.len());
    for (id, args, sla, guard) in specs {
        let (report, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "workspace",
            arguments: args,
            sla_tier: sla,
            token_guard: guard,
            warm_iters,
            timeout,
            note: None,
        })?;
        reports.push(report);
    }
    Ok(reports)
}

/// Run warm-reuse/scope-changing `workspace(prepare)` and all `3` `reset` scopes.
pub fn run_workspace_teardown_cases(
    server: &mut ProfiledServer,
    tier: &str,
    workspace: &str,
) -> Result<Vec<CaseReport>> {
    let mut reports = Vec::new();
    let long_timeout = Duration::from_secs(300);
    let short_timeout = Duration::from_secs(60);

    let (mut warm_hg, warm_hg_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "workspace.prepare.hypergraph_warm_reuse",
        tool: "workspace",
        arguments: json!({
            "workspace": workspace,
            "action": "prepare",
            "target": "hypergraph"
        }),
        sla_tier: SlaTier::Tier2Scan,
        token_guard: TokenGuard::LeanDefault,
        warm_iters: 1,
        timeout: long_timeout,
        note: None,
    })?;
    warm_hg.note = format_prepare_outcome(warm_hg_payload.as_ref());
    reports.push(warm_hg);

    let (mut all_prep, all_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "workspace.prepare.all",
        tool: "workspace",
        arguments: json!({
            "workspace": workspace,
            "action": "prepare",
            "target": "all"
        }),
        sla_tier: SlaTier::Tier2Scan,
        token_guard: TokenGuard::LeanDefault,
        warm_iters: 0,
        timeout: long_timeout,
        note: Some("combined hypergraph + BM25 prepare (`target=all`)".to_owned()),
    })?;
    if let Some(detail) = format_prepare_outcome(all_payload.as_ref()) {
        all_prep.note = Some(format!("target=all ({detail})"));
    }
    reports.push(all_prep);

    let (mut ws_only, ws_only_payload) = server.measure_case(CaseSpec {
        tier_label: tier,
        id: "workspace.prepare.hypergraph_workspace_only",
        tool: "workspace",
        arguments: json!({
            "workspace": workspace,
            "action": "prepare",
            "target": "hypergraph",
            "native_fact_scope": "workspace_only"
        }),
        sla_tier: SlaTier::Tier4ColdBuild,
        token_guard: TokenGuard::OptInLarge,
        warm_iters: 0,
        timeout: long_timeout,
        note: Some("hypergraph build with native_fact_scope=workspace_only".to_owned()),
    })?;
    if let Some(detail) = format_prepare_outcome(ws_only_payload.as_ref()) {
        ws_only.note = Some(format!("native_fact_scope=workspace_only ({detail})"));
    }
    reports.push(ws_only);

    for (id, scope) in [
        ("workspace.reset.search_cache_only", "search_cache_only"),
        ("workspace.reset.sync_tracking_only", "sync_tracking_only"),
        ("workspace.reset.workspace", "workspace"),
    ] {
        let (rep, _) = server.measure_case(CaseSpec {
            tier_label: tier,
            id,
            tool: "workspace",
            arguments: json!({
                "workspace": workspace,
                "action": "reset",
                "scope": scope
            }),
            sla_tier: SlaTier::Tier1Point,
            token_guard: TokenGuard::LeanDefault,
            warm_iters: 0,
            timeout: short_timeout,
            note: None,
        })?;
        reports.push(rep);
    }

    Ok(reports)
}

/// Measure `native_fact_scope=workspace_and_dependencies` in an isolated server after `reset`.
pub fn run_prepare_deps_scope_case(
    launch: ServerLaunch<'_>,
    clk_tck: f64,
    tier: &str,
    workspace: &str,
) -> Result<(CaseReport, u64)> {
    let mut server = ProfiledServer::spawn(launch, clk_tck)?;
    let pre = server.sample_now().unwrap_or_default();
    let timeout = Duration::from_secs(240);
    let started = std::time::Instant::now();
    let spec = CaseSpec {
        tier_label: tier,
        id: "workspace.prepare.hypergraph_workspace_and_dependencies",
        tool: "workspace",
        arguments: json!({
            "workspace": workspace,
            "action": "prepare",
            "target": "hypergraph",
            "native_fact_scope": "workspace_and_dependencies"
        }),
        sla_tier: SlaTier::Tier4ColdBuild,
        token_guard: TokenGuard::OptInLarge,
        warm_iters: 0,
        timeout,
        note: Some("hypergraph build with native_fact_scope=workspace_and_dependencies".to_owned()),
    };
    let res = server.measure_case(spec.clone());
    let hwm_kib = server.sample_now().map_or(0, |s| s.vm_hwm_kib);

    match res {
        Ok((mut rep, payload)) => {
            if let Some(detail) = format_prepare_outcome(payload.as_ref()) {
                rep.note = Some(format!(
                    "native_fact_scope=workspace_and_dependencies ({detail})"
                ));
            }
            server.shutdown();
            Ok((rep, hwm_kib))
        }
        Err(err) => {
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            let post = server.sample_now().unwrap_or(pre);
            let peak = post.vm_hwm_kib.max(hwm_kib);
            drop(server);
            let report = timeout_case_report(&spec, elapsed_ms, pre, post, peak, &err);
            Ok((report, peak))
        }
    }
}

fn format_prepare_outcome(payload: Option<&Value>) -> Option<String> {
    let payload = payload?;
    let reused = payload.get("reused").and_then(Value::as_bool);
    let reason = payload.get("rebuild_reason").and_then(Value::as_str);
    match (reused, reason) {
        (Some(r), Some(why)) => Some(format!("reused={r}, rebuild_reason={why}")),
        (Some(r), None) => Some(format!("reused={r}")),
        (None, Some(why)) => Some(format!("rebuild_reason={why}")),
        (None, None) => None,
    }
}
