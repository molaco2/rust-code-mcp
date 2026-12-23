// rmc-boundary: test-tooling
//! Reusable release-binary MCP stdio performance, CPU, RAM, disk, and token-cost auditor.
//!
//! Spawns `target/release/rust-code-mcp --artifact-root <isolated-dir>` over piped stdio
//! JSON-RPC, measures 100% of `workspace`, `discover`, `observe`, and `build_codemap`
//! options using Linux `/proc/<pid>` telemetry, runs a 50-call sustained leak probe,
//! and cleans up the throwaway artifact root on exit.

#[path = "perf_audit/cache_seed.rs"]
mod cache_seed;
#[path = "perf_audit/cases_discover_core.rs"]
mod cases_discover_core;
#[path = "perf_audit/cases_discover_similarity.rs"]
mod cases_discover_similarity;
#[path = "perf_audit/cases_discover_structural.rs"]
mod cases_discover_structural;
#[path = "perf_audit/cases_discover_summary.rs"]
mod cases_discover_summary;
#[path = "perf_audit/cases_observe.rs"]
mod cases_observe;
#[path = "perf_audit/cases_trail_codemap.rs"]
mod cases_trail_codemap;
#[path = "perf_audit/cases_workspace.rs"]
mod cases_workspace;
#[path = "perf_audit/fixtures.rs"]
mod fixtures;
#[path = "perf_audit/proc_metrics.rs"]
mod proc_metrics;
#[path = "perf_audit/stdio_client.rs"]
mod stdio_client;

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::cache_seed::{seed_cached_embeddings, validate_artifact_root};
use crate::cases_discover_core::run_discover_search_cases;
use crate::cases_discover_similarity::run_discover_similarity_cases;
use crate::cases_discover_structural::run_discover_structural_cases;
use crate::cases_discover_summary::run_discover_summary_and_contents;
use crate::cases_observe::run_observe_core_cases;
use crate::cases_trail_codemap::{run_codemap_cases, run_follow_trail_cases, run_leak_probe};
use crate::cases_workspace::{
    run_prepare_cold_cases, run_prepare_deps_scope_case, run_workspace_read_cases,
    run_workspace_teardown_cases,
};
use crate::fixtures::discover_fixtures;
use crate::proc_metrics::{
    AuditReport, SeedSummary, SlaSeverity, bytes_to_mib, measure_disk_footprint, system_clk_tck,
};
use crate::stdio_client::{ProfiledServer, ServerLaunch};

const SEEDED_BENCH_QUERY: &str = "workspace graph snapshot query handler state";

struct CliArgs {
    workspace: PathBuf,
    tier: String,
    artifact_root: PathBuf,
    server: PathBuf,
    seed_cache_from: Option<PathBuf>,
    output: Option<PathBuf>,
    keep_artifacts: bool,
    warm_iters_t12: usize,
    warm_iters_t3: usize,
    leak_calls: usize,
}

struct ArtifactCleanupGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for ArtifactCleanupGuard {
    fn drop(&mut self) {
        if !self.keep && self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn main() -> Result<()> {
    let args = parse_args(env::args().skip(1))?;
    if !args.server.is_file() {
        bail!(
            "release binary not found at {}; build with `cargo build --release -p rust-code-mcp`",
            args.server.display()
        );
    }
    if !args.workspace.is_dir() {
        bail!(
            "workspace directory not found: {}",
            args.workspace.display()
        );
    }
    if args.leak_calls < 20 {
        bail!(
            "--leak-calls must be >= 20 so post-warmup regression has >= 10 points (got {})",
            args.leak_calls
        );
    }
    validate_artifact_root(
        &args.artifact_root,
        &args.workspace,
        args.seed_cache_from.as_deref(),
    )?;

    if args.artifact_root.exists() {
        fs::remove_dir_all(&args.artifact_root).with_context(|| {
            format!(
                "clear previous throwaway artifact root {}",
                args.artifact_root.display()
            )
        })?;
    }
    fs::create_dir_all(&args.artifact_root).with_context(|| {
        format!(
            "create isolated artifact root {}",
            args.artifact_root.display()
        )
    })?;
    let _cleanup = ArtifactCleanupGuard {
        path: args.artifact_root.clone(),
        keep: args.keep_artifacts,
    };

    let clk_tck = system_clk_tck();
    let ws_str = args.workspace.display().to_string();
    eprintln!(
        "[perf_audit] tier={} workspace={} server={} clk_tck={clk_tck}",
        args.tier,
        ws_str,
        args.server.display()
    );

    // Phase 1: Pure cold build & fixture discovery on an empty isolated artifact root.
    let mut setup_server = ProfiledServer::spawn(
        ServerLaunch {
            binary: &args.server,
            artifact_root: &args.artifact_root,
            offline_openrouter_guard: false,
        },
        clk_tck,
    )?;
    eprintln!(
        "[perf_audit] phase 1: cold prepare (server pid={})",
        setup_server.pid()
    );

    let mut all_cases = run_prepare_cold_cases(&mut setup_server, &args.tier, &ws_str)?;
    let cold_disk_footprint = measure_disk_footprint(&args.artifact_root);
    let mut peak_hwm_kib = setup_server.sample_now().map_or(0, |s| s.vm_hwm_kib);
    eprintln!(
        "[perf_audit] cold disk footprint: total={:.1} MiB (graphs={:.1} MiB, index={:.1} MiB, unit-inputs={:.2} MiB)",
        bytes_to_mib(cold_disk_footprint.total_bytes),
        bytes_to_mib(cold_disk_footprint.graphs_bytes),
        bytes_to_mib(cold_disk_footprint.index_bytes),
        bytes_to_mib(cold_disk_footprint.unit_inputs_bytes)
    );

    let mut fx = discover_fixtures(&mut setup_server, &args.workspace, SEEDED_BENCH_QUERY)?;
    eprintln!(
        "[perf_audit] fixtures: primary_crate={} secondary_crate={} fn={} called_fn={} mod={}",
        fx.primary_crate,
        fx.secondary_crate,
        fx.sample_fn_qname,
        fx.sample_called_fn_qname,
        fx.sample_mod_qname
    );
    setup_server.shutdown();

    // Phase 2: Optional strictly read-only embedding cache seeding ($0 spend).
    let seed_summary = match &args.seed_cache_from {
        Some(seed_dir) => {
            let seeded = seed_cached_embeddings(
                seed_dir,
                &args.artifact_root,
                &args.workspace,
                SEEDED_BENCH_QUERY,
            )?;
            if let Some(profile) = &seeded.profile
                && seeded.carried_units > 0
            {
                fx.embedding_profile = profile.clone();
                fx.has_cached_embeddings = true;
            }
            eprintln!(
                "[perf_audit] phase 2 seed: {}",
                seeded.note.as_deref().unwrap_or("none")
            );
            seeded
        }
        None => SeedSummary::default(),
    };

    // Phase 3: Clean measurement server for the full 100% option matrix + 50-call leak probe.
    let mut bench_server = ProfiledServer::spawn(
        ServerLaunch {
            binary: &args.server,
            artifact_root: &args.artifact_root,
            offline_openrouter_guard: fx.has_cached_embeddings,
        },
        clk_tck,
    )?;
    eprintln!(
        "[perf_audit] phase 3: full matrix (server pid={}, cached_embeddings={})",
        bench_server.pid(),
        fx.has_cached_embeddings
    );

    all_cases.extend(run_workspace_read_cases(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
    )?);
    eprintln!(
        "[perf_audit] workspace read cases complete ({} total)",
        all_cases.len()
    );

    all_cases.extend(run_discover_search_cases(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
    )?);
    all_cases.extend(run_discover_similarity_cases(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
        args.warm_iters_t3,
    )?);
    all_cases.extend(run_discover_structural_cases(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
    )?);
    all_cases.extend(run_discover_summary_and_contents(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
    )?);
    eprintln!(
        "[perf_audit] discover cases complete ({} total)",
        all_cases.len()
    );

    all_cases.extend(run_observe_core_cases(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
    )?);
    all_cases.extend(run_follow_trail_cases(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
    )?);
    eprintln!(
        "[perf_audit] observe cases complete ({} total)",
        all_cases.len()
    );

    all_cases.extend(run_codemap_cases(
        &mut bench_server,
        &args.tier,
        &fx,
        args.warm_iters_t12,
    )?);
    eprintln!(
        "[perf_audit] build_codemap cases complete ({} total)",
        all_cases.len()
    );

    // Phase 4: 50-call sustained mixed-tool memory leak probe.
    let leak_report = run_leak_probe(&mut bench_server, &fx, args.leak_calls)?;
    eprintln!(
        "[perf_audit] phase 4 leak probe: calls={} slope={:.3} MiB/call delta_10_50={:.2} MiB failures={} stale_answers={}",
        leak_report.total_calls,
        leak_report.slope_mib_per_call,
        leak_report.delta_10_to_50_mib,
        leak_report.rpc_failures,
        leak_report.stale_answer_count
    );

    // Phase 5: Teardown cases (`prepare` warm reuse / `target=all` / `workspace_only` + all 3 `reset` scopes).
    all_cases.extend(run_workspace_teardown_cases(
        &mut bench_server,
        &args.tier,
        &ws_str,
    )?);
    if let Ok(sample) = bench_server.sample_now() {
        peak_hwm_kib = peak_hwm_kib.max(sample.vm_hwm_kib);
    }
    bench_server.shutdown();

    // Phase 5b: Isolated `native_fact_scope=workspace_and_dependencies` measurement on the reset root.
    let (deps_case, deps_hwm_kib) = run_prepare_deps_scope_case(
        ServerLaunch {
            binary: &args.server,
            artifact_root: &args.artifact_root,
            offline_openrouter_guard: false,
        },
        clk_tck,
        &args.tier,
        &ws_str,
    )?;
    peak_hwm_kib = peak_hwm_kib.max(deps_hwm_kib);
    all_cases.push(deps_case);

    let unexpected_rpc_errors = all_cases.iter().filter(|c| !c.rpc_ok).count();
    let high_count = all_cases
        .iter()
        .filter(|c| c.sla_verdict == SlaSeverity::High)
        .count();
    let med_count = all_cases
        .iter()
        .filter(|c| c.sla_verdict == SlaSeverity::Medium)
        .count();
    let low_count = all_cases
        .iter()
        .filter(|c| c.sla_verdict == SlaSeverity::Low)
        .count();

    let report = AuditReport {
        tier: args.tier,
        workspace: ws_str,
        server_binary: args.server.display().to_string(),
        clk_tck,
        cold_disk_footprint,
        seed_summary,
        cases: all_cases,
        leak_report,
        unexpected_rpc_errors,
        server_peak_hwm_kib: peak_hwm_kib,
    };

    let json_text = serde_json::to_string_pretty(&report)?;
    match &args.output {
        Some(path) => {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, &json_text)
                .with_context(|| format!("write audit JSON to {}", path.display()))?;
            eprintln!("[perf_audit] wrote JSON report to {}", path.display());
        }
        None => println!("{json_text}"),
    }

    eprintln!(
        "[perf_audit] done: total_cases={} rpc_errors={} high={} medium={} low={} peak_hwm={:.1} MiB",
        report.cases.len(),
        unexpected_rpc_errors,
        high_count,
        med_count,
        low_count,
        peak_hwm_kib as f64 / 1024.0
    );
    Ok(())
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<CliArgs> {
    let mut workspace: Option<PathBuf> = None;
    let mut tier = "M".to_owned();
    let mut artifact_root: Option<PathBuf> = None;
    let mut server = default_release_binary();
    let mut seed_cache_from: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut keep_artifacts = false;
    let mut warm_iters_t12 = 5_usize;
    let mut warm_iters_t3 = 3_usize;
    let mut leak_calls = 50_usize;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--workspace" => workspace = Some(PathBuf::from(next_val(&mut args, "--workspace")?)),
            "--tier" => tier = next_val(&mut args, "--tier")?,
            "--artifact-root" => {
                artifact_root = Some(PathBuf::from(next_val(&mut args, "--artifact-root")?));
            }
            "--server" => server = PathBuf::from(next_val(&mut args, "--server")?),
            "--seed-cache-from" => {
                seed_cache_from = Some(PathBuf::from(next_val(&mut args, "--seed-cache-from")?));
            }
            "--output" => output = Some(PathBuf::from(next_val(&mut args, "--output")?)),
            "--keep-artifacts" => keep_artifacts = true,
            "--warm-iters-t12" => {
                warm_iters_t12 = next_val(&mut args, "--warm-iters-t12")?.parse()?;
            }
            "--warm-iters-t3" => {
                warm_iters_t3 = next_val(&mut args, "--warm-iters-t3")?.parse()?;
            }
            "--leak-calls" => {
                leak_calls = next_val(&mut args, "--leak-calls")?.parse()?;
            }
            "-h" | "--help" => {
                eprintln!(
                    "usage: perf_audit --workspace PATH [--tier M|L|XL] [--artifact-root PATH] \
                     [--server PATH] [--seed-cache-from PATH] [--output PATH] [--keep-artifacts]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument `{other}`"),
        }
    }

    let workspace = workspace.context("--workspace PATH is required")?;
    let artifact_root = artifact_root.unwrap_or_else(|| {
        Path::new("target")
            .join("test-data")
            .join(format!("perf-audit-{}", tier.to_lowercase()))
    });

    Ok(CliArgs {
        workspace,
        tier,
        artifact_root,
        server,
        seed_cache_from,
        output,
        keep_artifacts,
        warm_iters_t12,
        warm_iters_t3,
        leak_calls,
    })
}

fn next_val(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    args.next()
        .with_context(|| format!("{flag} requires a value"))
}

fn default_release_binary() -> PathBuf {
    PathBuf::from("target")
        .join("release")
        .join("rust-code-mcp")
}
