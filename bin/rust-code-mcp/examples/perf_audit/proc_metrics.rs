// rmc-boundary: test-tooling
//! Linux `/proc` telemetry, disk footprint measurement, and SLA grading types.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use walkdir::WalkDir;

const AT_CLKTCK: u64 = 17;
const FALLBACK_CLK_TCK: f64 = 100.0;
const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;
const KIB_PER_MIB: f64 = 1024.0;

/// One point-in-time sample of a Linux server process from `/proc/<pid>`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcSample {
    pub utime_ticks: u64,
    pub stime_ticks: u64,
    pub vm_rss_kib: u64,
    pub vm_hwm_kib: u64,
    pub pss_kib: u64,
    pub rss_anon_kib: u64,
}

/// Performance SLA tier defined by Plan Section 3.4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SlaTier {
    Tier1Point,
    Tier2Scan,
    Tier3Heavy,
    Tier4ColdBuild,
}

/// Resulting SLA verdict for one measured case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SlaSeverity {
    Pass,
    Low,
    Medium,
    High,
    Error,
}

/// Whether a default/lean response is subject to the 4,000-token guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenGuard {
    LeanDefault,
    OptInLarge,
}

/// On-disk artifact footprint under the isolated `--artifact-root`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DiskFootprint {
    pub graphs_bytes: u64,
    pub index_bytes: u64,
    pub unit_inputs_bytes: u64,
    pub query_vectors_bytes: u64,
    pub other_bytes: u64,
    pub total_bytes: u64,
}

/// Summary of read-only cached embedding seeding (`$0` OpenRouter spend).
#[derive(Debug, Clone, Default, Serialize)]
pub struct SeedSummary {
    pub enabled: bool,
    pub source_dir: Option<String>,
    pub workspace_key: Option<String>,
    pub profile: Option<String>,
    pub carried_units: u64,
    pub missing_units: u64,
    pub query_vector_seeded: bool,
    pub note: Option<String>,
}

/// Full per-case telemetry across cold and warm invocations.
#[derive(Debug, Clone, Serialize)]
pub struct CaseReport {
    pub id: String,
    pub tool: String,
    pub sla_tier: SlaTier,
    pub warm_iters: usize,
    pub cold_ms: f64,
    pub warm_p50_ms: f64,
    pub warm_p95_ms: f64,
    pub warm_max_ms: f64,
    pub cpu_cold_ms: f64,
    pub cpu_warm_avg_ms: f64,
    pub rss_before_kib: u64,
    pub rss_after_kib: u64,
    pub rss_delta_kib: i64,
    pub hwm_kib: u64,
    pub pss_kib: u64,
    pub rss_anon_kib: u64,
    pub wire_bytes: usize,
    pub token_cost: Option<u64>,
    pub rpc_ok: bool,
    pub error_detail: Option<String>,
    pub diagnostic_kinds: Vec<String>,
    pub sla_verdict: SlaSeverity,
    pub sla_reasons: Vec<String>,
    pub note: Option<String>,
}

/// One memory checkpoint inside the 50-call sustained mixed-tool leak probe.
#[derive(Debug, Clone, Serialize)]
pub struct LeakCheckpoint {
    pub call_index: usize,
    pub case_label: String,
    pub vm_rss_kib: u64,
    pub vm_hwm_kib: u64,
    pub pss_kib: u64,
    pub rss_anon_kib: u64,
}

/// Aggregated result of the 50-call sustained mixed-tool memory leak probe.
#[derive(Debug, Clone, Serialize)]
pub struct LeakReport {
    pub total_calls: usize,
    pub rpc_failures: usize,
    pub stale_answer_count: usize,
    pub diagnostic_kinds: Vec<String>,
    pub checkpoints: Vec<LeakCheckpoint>,
    pub slope_mib_per_call: f64,
    pub delta_10_to_50_mib: f64,
    pub peak_hwm_mib: f64,
    pub passed: bool,
}

/// Complete machine-readable performance audit output for one workspace tier.
#[derive(Debug, Clone, Serialize)]
pub struct AuditReport {
    pub tier: String,
    pub workspace: String,
    pub server_binary: String,
    pub clk_tck: f64,
    pub cold_disk_footprint: DiskFootprint,
    pub seed_summary: SeedSummary,
    pub cases: Vec<CaseReport>,
    pub leak_report: LeakReport,
    pub unexpected_rpc_errors: usize,
    pub server_peak_hwm_kib: u64,
}

/// Read kernel `AT_CLKTCK` from `/proc/self/auxv` without spawning a subprocess.
pub fn system_clk_tck() -> f64 {
    let Ok(bytes) = fs::read("/proc/self/auxv") else {
        return FALLBACK_CLK_TCK;
    };
    let word = std::mem::size_of::<usize>();
    let pair = word * 2;
    for chunk in bytes.chunks_exact(pair) {
        let key = read_native_word(&chunk[..word]);
        let val = read_native_word(&chunk[word..pair]);
        if key == 0 {
            break;
        }
        if key == AT_CLKTCK && val > 0 {
            return val as f64;
        }
    }
    FALLBACK_CLK_TCK
}

fn read_native_word(bytes: &[u8]) -> u64 {
    match bytes.len() {
        8 => u64::from_ne_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]),
        4 => u64::from(u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
        _ => 0,
    }
}

/// Read CPU ticks and memory counters for `pid` from `/proc/<pid>`.
pub fn sample_proc(pid: u32) -> Result<ProcSample> {
    let stat_path = format!("/proc/{pid}/stat");
    let stat =
        fs::read_to_string(&stat_path).with_context(|| format!("failed reading {stat_path}"))?;
    let (utime_ticks, stime_ticks) = parse_proc_stat_cpu(&stat)?;

    let status_path = format!("/proc/{pid}/status");
    let status = fs::read_to_string(&status_path)
        .with_context(|| format!("failed reading {status_path}"))?;
    let vm_rss_kib = parse_kib_field(&status, "VmRSS:").unwrap_or(0);
    let vm_hwm_kib = parse_kib_field(&status, "VmHWM:").unwrap_or(0);
    let status_rss_anon = parse_kib_field(&status, "RssAnon:").unwrap_or(0);

    let rollup_path = format!("/proc/{pid}/smaps_rollup");
    let (pss_kib, rollup_anon) = match fs::read_to_string(&rollup_path) {
        Ok(rollup) => (
            parse_kib_field(&rollup, "Pss:").unwrap_or(0),
            parse_kib_field(&rollup, "Anonymous:")
                .or_else(|| parse_kib_field(&rollup, "Pss_Anon:"))
                .unwrap_or(0),
        ),
        Err(_) => (0, 0),
    };
    let rss_anon_kib = if status_rss_anon > 0 {
        status_rss_anon
    } else {
        rollup_anon
    };

    Ok(ProcSample {
        utime_ticks,
        stime_ticks,
        vm_rss_kib,
        vm_hwm_kib,
        pss_kib,
        rss_anon_kib,
    })
}

fn parse_proc_stat_cpu(stat: &str) -> Result<(u64, u64)> {
    let after_comm = stat
        .rfind(')')
        .and_then(|idx| stat.get(idx + 1..))
        .ok_or_else(|| anyhow!("malformed /proc/<pid>/stat line"))?;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // Fields after `)` begin at field 3 (`state`). Field 14 = utime (index 11),
    // field 15 = stime (index 12).
    if fields.len() <= 12 {
        return Err(anyhow!(
            "unexpected field count in /proc/<pid>/stat: {}",
            fields.len()
        ));
    }
    let utime = fields[11]
        .parse::<u64>()
        .context("failed parsing utime from /proc/<pid>/stat")?;
    let stime = fields[12]
        .parse::<u64>()
        .context("failed parsing stime from /proc/<pid>/stat")?;
    Ok((utime, stime))
}

fn parse_kib_field(content: &str, prefix: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let rest = line.strip_prefix(prefix)?;
        rest.split_whitespace().next()?.parse::<u64>().ok()
    })
}

/// Convert tick delta into CPU milliseconds.
pub fn cpu_delta_ms(before: ProcSample, after: ProcSample, clk_tck: f64) -> f64 {
    let before_total = before.utime_ticks.saturating_add(before.stime_ticks);
    let after_total = after.utime_ticks.saturating_add(after.stime_ticks);
    let delta_ticks = after_total.saturating_sub(before_total);
    (delta_ticks as f64) * 1000.0 / clk_tck
}

/// Walk the isolated artifact root and categorize exact on-disk bytes.
pub fn measure_disk_footprint(artifact_root: &Path) -> DiskFootprint {
    let mut fp = DiskFootprint::default();
    if !artifact_root.exists() {
        return fp;
    }
    for entry in WalkDir::new(artifact_root).into_iter().flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let len = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        fp.total_bytes = fp.total_bytes.saturating_add(len);
        let rel = entry
            .path()
            .strip_prefix(artifact_root)
            .ok()
            .and_then(|p| p.components().next())
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("");
        match rel {
            "graphs" => fp.graphs_bytes = fp.graphs_bytes.saturating_add(len),
            "index" => fp.index_bytes = fp.index_bytes.saturating_add(len),
            "unit-inputs" => fp.unit_inputs_bytes = fp.unit_inputs_bytes.saturating_add(len),
            "query-vectors" => {
                fp.query_vectors_bytes = fp.query_vectors_bytes.saturating_add(len);
            }
            _ => fp.other_bytes = fp.other_bytes.saturating_add(len),
        }
    }
    fp
}

/// Compute percentile (`0.0..=1.0`) on a non-empty slice of timings.
pub fn percentile(samples: &[f64], p: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

/// Compute ordinary least-squares slope in MiB/call for `(call_index, rss_kib)` pairs.
pub fn linear_rss_slope_mib(points: &[(usize, u64)]) -> f64 {
    if points.len() < 2 {
        return 0.0;
    }
    let n = points.len() as f64;
    let mean_x = points.iter().map(|(x, _)| *x as f64).sum::<f64>() / n;
    let mean_y = points
        .iter()
        .map(|(_, y)| *y as f64 / KIB_PER_MIB)
        .sum::<f64>()
        / n;
    let mut num = 0.0;
    let mut den = 0.0;
    for (x, y) in points {
        let dx = *x as f64 - mean_x;
        let dy = (*y as f64 / KIB_PER_MIB) - mean_y;
        num += dx * dy;
        den += dx * dx;
    }
    if den.abs() < f64::EPSILON {
        0.0
    } else {
        num / den
    }
}

/// Grade one case against Plan Section 3.4 hard performance SLAs.
pub fn grade_case(
    tier_label: &str,
    sla_tier: SlaTier,
    token_guard: TokenGuard,
    report: &CaseReport,
) -> (SlaSeverity, Vec<String>) {
    if !report.rpc_ok {
        return (
            SlaSeverity::Error,
            vec![format!(
                "unexpected RPC/tool error: {}",
                report.error_detail.as_deref().unwrap_or("unknown")
            )],
        );
    }

    let mut worst = SlaSeverity::Pass;
    let mut reasons = Vec::new();
    let mut bump = |sev: SlaSeverity, msg: String| {
        if severity_rank(sev) > severity_rank(worst) {
            worst = sev;
        }
        reasons.push(msg);
    };

    let lat = if report.warm_iters > 0 {
        report.warm_p50_ms
    } else {
        report.cold_ms
    };
    let cpu = if report.warm_iters > 0 {
        report.cpu_warm_avg_ms
    } else {
        report.cpu_cold_ms
    };
    let rss_delta_mib = report.rss_delta_kib as f64 / KIB_PER_MIB;
    let hwm_gib = report.hwm_kib as f64 / (KIB_PER_MIB * 1024.0);

    match sla_tier {
        SlaTier::Tier1Point => {
            if lat > 500.0 {
                bump(SlaSeverity::High, format!("warm_p50 {lat:.1}ms > 500ms"));
            } else if lat > 150.0 {
                bump(SlaSeverity::Medium, format!("warm_p50 {lat:.1}ms > 150ms"));
            } else if lat > 50.0 {
                bump(SlaSeverity::Low, format!("warm_p50 {lat:.1}ms > 50ms"));
            }
            if cpu > 150.0 {
                bump(SlaSeverity::Medium, format!("cpu_warm {cpu:.1}ms > 150ms"));
            } else if cpu > 50.0 {
                bump(SlaSeverity::Low, format!("cpu_warm {cpu:.1}ms > 50ms"));
            }
            if rss_delta_mib > 32.0 {
                bump(
                    SlaSeverity::Medium,
                    format!("rss_delta {rss_delta_mib:.1}MiB > 32MiB"),
                );
            }
        }
        SlaTier::Tier2Scan => {
            if lat > 2000.0 {
                bump(SlaSeverity::High, format!("warm_p50 {lat:.1}ms > 2000ms"));
            } else if lat > 750.0 {
                bump(SlaSeverity::Medium, format!("warm_p50 {lat:.1}ms > 750ms"));
            } else if lat > 250.0 {
                bump(SlaSeverity::Low, format!("warm_p50 {lat:.1}ms > 250ms"));
            }
            if cpu > 750.0 {
                bump(SlaSeverity::Medium, format!("cpu_warm {cpu:.1}ms > 750ms"));
            } else if cpu > 250.0 {
                bump(SlaSeverity::Low, format!("cpu_warm {cpu:.1}ms > 250ms"));
            }
            if rss_delta_mib > 128.0 {
                bump(
                    SlaSeverity::Medium,
                    format!("rss_delta {rss_delta_mib:.1}MiB > 128MiB"),
                );
            }
        }
        SlaTier::Tier3Heavy => {
            let is_bm25_prepare = report.id.starts_with("workspace.prepare.bm25");
            let cap_ms = if is_bm25_prepare { 5000.0 } else { 1500.0 };
            if lat > cap_ms * 2.0 {
                bump(
                    SlaSeverity::High,
                    format!("latency {lat:.1}ms > {:.0}ms", cap_ms * 2.0),
                );
            } else if lat > cap_ms {
                bump(
                    SlaSeverity::Medium,
                    format!("latency {lat:.1}ms > {cap_ms:.0}ms"),
                );
            }
            if rss_delta_mib > 256.0 {
                bump(
                    SlaSeverity::Medium,
                    format!("rss_delta {rss_delta_mib:.1}MiB > 256MiB"),
                );
            }
        }
        SlaTier::Tier4ColdBuild => {
            let (wall_cap_ms, hwm_cap_gib) = match tier_label {
                "M" => (20_000.0, 1.0),
                "L" => (40_000.0, 2.0),
                _ => (60_000.0, 3.0),
            };
            if report.cold_ms > wall_cap_ms {
                bump(
                    SlaSeverity::High,
                    format!("cold_ms {:.1}ms > {wall_cap_ms:.0}ms", report.cold_ms),
                );
            }
            if hwm_gib > hwm_cap_gib {
                bump(
                    SlaSeverity::High,
                    format!("hwm {hwm_gib:.2}GiB > {hwm_cap_gib:.1}GiB"),
                );
            }
        }
    }

    if token_guard == TokenGuard::LeanDefault
        && let Some(tokens) = report.token_cost
        && tokens > 4000
    {
        bump(
            SlaSeverity::Medium,
            format!("token_cost {tokens} > 4000 lean guard"),
        );
    }

    (worst, reasons)
}

fn severity_rank(sev: SlaSeverity) -> u8 {
    match sev {
        SlaSeverity::Pass => 0,
        SlaSeverity::Low => 1,
        SlaSeverity::Medium => 2,
        SlaSeverity::High => 3,
        SlaSeverity::Error => 4,
    }
}

/// Convert bytes to MiB for concise logging.
pub fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / BYTES_PER_MIB
}
