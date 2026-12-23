// rmc-boundary: test-tooling
//! Reusable stdio JSON-RPC client for profiling `target/release/rust-code-mcp`.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use crate::proc_metrics::{
    CaseReport, ProcSample, SlaSeverity, SlaTier, TokenGuard, cpu_delta_ms, grade_case, percentile,
    sample_proc,
};

/// Single measured MCP `tools/call` outcome.
#[derive(Debug, Clone)]
pub struct CallOutcome {
    pub wall_ms: f64,
    pub cpu_ms: f64,
    pub pre: ProcSample,
    pub post: ProcSample,
    pub wire_bytes: usize,
    pub token_cost: Option<u64>,
    pub rpc_ok: bool,
    pub error_detail: Option<String>,
    pub payload: Option<Value>,
    pub diagnostic_kinds: Vec<String>,
}

/// Parameters for running one cold + N warm benchmark case.
#[derive(Debug, Clone)]
pub struct CaseSpec<'a> {
    pub tier_label: &'a str,
    pub id: &'a str,
    pub tool: &'a str,
    pub arguments: Value,
    pub sla_tier: SlaTier,
    pub token_guard: TokenGuard,
    pub warm_iters: usize,
    pub timeout: Duration,
    pub note: Option<String>,
}

/// Configuration for launching the profiled MCP server child process.
#[derive(Debug, Clone)]
pub struct ServerLaunch<'a> {
    pub binary: &'a Path,
    pub artifact_root: &'a Path,
    pub offline_openrouter_guard: bool,
}

/// Owned child MCP server speaking newline-delimited JSON-RPC over stdio.
pub struct ProfiledServer {
    child: Child,
    pid: u32,
    stdin: Option<ChildStdin>,
    rx: Receiver<std::io::Result<String>>,
    next_id: u64,
    clk_tck: f64,
}

impl ProfiledServer {
    /// Spawn `rust-code-mcp --artifact-root <dir>` and complete MCP initialization.
    pub fn spawn(launch: ServerLaunch<'_>, clk_tck: f64) -> Result<Self> {
        let mut cmd = Command::new(launch.binary);
        cmd.arg("--artifact-root")
            .arg(launch.artifact_root)
            .env("RUST_LOG", "error")
            .env_remove("RMC_MODE")
            .env_remove("RMC_LEGACY_CARGO")
            .env_remove("RMC_UNIT_INPUTS")
            .env_remove("RMC_BACKGROUND_SYNC")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        if launch.offline_openrouter_guard {
            // Guarantees $0 OpenRouter spend: discard loopback refuses any accidental HTTP call.
            cmd.env("OPENROUTER_API_KEY", "perf-audit-offline-cached-only")
                .env("RUST_CODE_MCP_OPENROUTER_BASE_URL", "http://127.0.0.1:9");
        } else {
            cmd.env_remove("OPENROUTER_API_KEY")
                .env_remove("RUST_CODE_MCP_OPENROUTER_BASE_URL");
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {}", launch.binary.display()))?;
        let pid = child.id();
        let stdout = child
            .stdout
            .take()
            .context("profiled server stdout was not piped")?;
        let stdin = child
            .stdin
            .take()
            .context("profiled server stdin was not piped")?;

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        let mut server = Self {
            child,
            pid,
            stdin: Some(stdin),
            rx,
            next_id: 1,
            clk_tck,
        };
        server.initialize()?;
        Ok(server)
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn sample_now(&self) -> Result<ProcSample> {
        sample_proc(self.pid)
    }

    fn initialize(&mut self) -> Result<()> {
        let resp = self.send_request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {
                    "name": "rmc-perf-audit",
                    "version": "1.0.0"
                }
            }),
            Duration::from_secs(30),
        )?;
        if resp.0.get("error").is_some() {
            return Err(anyhow!("MCP initialize failed: {}", resp.0));
        }
        self.send_notification("notifications/initialized", json!({}))?;
        Ok(())
    }

    fn send_notification(&mut self, method: &str, params: Value) -> Result<()> {
        let stdin = self.stdin.as_mut().context("server stdin already closed")?;
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        serde_json::to_writer(&mut *stdin, &msg)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    fn send_request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<(Value, usize)> {
        let id = self.next_id;
        self.next_id += 1;
        let stdin = self.stdin.as_mut().context("server stdin already closed")?;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        serde_json::to_writer(&mut *stdin, &msg)?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!("timed out waiting for JSON-RPC response id {id}"));
            }
            let line = match self.rx.recv_timeout(remaining) {
                Ok(line) => line?,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(anyhow!("timed out waiting for JSON-RPC response id {id}"));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(anyhow!("server closed stdout before response id {id}"));
                }
            };
            let wire_bytes = line.len();
            let value: Value = serde_json::from_str(&line)
                .with_context(|| format!("non-JSON line on server stdout: {line:?}"))?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok((value, wire_bytes));
            }
        }
    }

    /// Execute one MCP tool call with exact wall, CPU, and memory telemetry.
    pub fn call_tool(
        &mut self,
        tool: &str,
        arguments: Value,
        timeout: Duration,
    ) -> Result<CallOutcome> {
        let pre = sample_proc(self.pid)?;
        let started = Instant::now();
        let (response, wire_bytes) = self.send_request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
            timeout,
        )?;
        let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
        let post = sample_proc(self.pid)?;
        let cpu_ms = cpu_delta_ms(pre, post, self.clk_tck);

        Ok(decode_tool_response(
            response, wire_bytes, wall_ms, cpu_ms, pre, post,
        ))
    }

    /// Run 1 cold + `spec.warm_iters` warm calls and build a graded `CaseReport`.
    pub fn measure_case(&mut self, spec: CaseSpec<'_>) -> Result<(CaseReport, Option<Value>)> {
        let cold = self.call_tool(spec.tool, spec.arguments.clone(), spec.timeout)?;
        let mut warm_latencies = Vec::with_capacity(spec.warm_iters);
        let mut warm_cpus = Vec::with_capacity(spec.warm_iters);
        let mut last = cold.clone();
        let mut all_ok = cold.rpc_ok;
        let mut first_error = cold.error_detail.clone();
        let mut diagnostic_kinds = cold.diagnostic_kinds.clone();

        if cold.rpc_ok {
            for _ in 0..spec.warm_iters {
                let sample = self.call_tool(spec.tool, spec.arguments.clone(), spec.timeout)?;
                warm_latencies.push(sample.wall_ms);
                warm_cpus.push(sample.cpu_ms);
                for kind in &sample.diagnostic_kinds {
                    if !diagnostic_kinds.contains(kind) {
                        diagnostic_kinds.push(kind.clone());
                    }
                }
                if !sample.rpc_ok && all_ok {
                    all_ok = false;
                    first_error = sample.error_detail.clone();
                }
                last = sample;
            }
        }

        let warm_p50_ms = if warm_latencies.is_empty() {
            cold.wall_ms
        } else {
            percentile(&warm_latencies, 0.50)
        };
        let warm_p95_ms = if warm_latencies.is_empty() {
            cold.wall_ms
        } else {
            percentile(&warm_latencies, 0.95)
        };
        let warm_max_ms = warm_latencies.iter().copied().fold(0.0_f64, f64::max).max(
            if warm_latencies.is_empty() {
                cold.wall_ms
            } else {
                0.0
            },
        );
        let cpu_warm_avg_ms = if warm_cpus.is_empty() {
            cold.cpu_ms
        } else {
            warm_cpus.iter().sum::<f64>() / (warm_cpus.len() as f64)
        };

        let rss_delta_kib = (last.post.vm_rss_kib as i64) - (cold.pre.vm_rss_kib as i64);
        let mut report = CaseReport {
            id: spec.id.to_owned(),
            tool: spec.tool.to_owned(),
            sla_tier: spec.sla_tier,
            warm_iters: warm_latencies.len(),
            cold_ms: round2(cold.wall_ms),
            warm_p50_ms: round2(warm_p50_ms),
            warm_p95_ms: round2(warm_p95_ms),
            warm_max_ms: round2(warm_max_ms),
            cpu_cold_ms: round2(cold.cpu_ms),
            cpu_warm_avg_ms: round2(cpu_warm_avg_ms),
            rss_before_kib: cold.pre.vm_rss_kib,
            rss_after_kib: last.post.vm_rss_kib,
            rss_delta_kib,
            hwm_kib: last.post.vm_hwm_kib,
            pss_kib: last.post.pss_kib,
            rss_anon_kib: last.post.rss_anon_kib,
            wire_bytes: cold.wire_bytes,
            token_cost: cold.token_cost,
            rpc_ok: all_ok,
            error_detail: first_error,
            diagnostic_kinds,
            sla_verdict: SlaSeverity::Pass,
            sla_reasons: Vec::new(),
            note: spec.note,
        };
        let (verdict, reasons) =
            grade_case(spec.tier_label, spec.sla_tier, spec.token_guard, &report);
        report.sla_verdict = verdict;
        report.sla_reasons = reasons;

        Ok((report, cold.payload))
    }

    /// Gracefully close stdin so the server runs its clean shutdown path, then reap.
    pub fn shutdown(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ProfiledServer {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn decode_tool_response(
    response: Value,
    wire_bytes: usize,
    wall_ms: f64,
    cpu_ms: f64,
    pre: ProcSample,
    post: ProcSample,
) -> CallOutcome {
    if let Some(error) = response.get("error") {
        return CallOutcome {
            wall_ms,
            cpu_ms,
            pre,
            post,
            wire_bytes,
            token_cost: None,
            rpc_ok: false,
            error_detail: Some(error.to_string()),
            payload: None,
            diagnostic_kinds: Vec::new(),
        };
    }

    let is_error = response
        .pointer("/result/isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let first_text = response
        .pointer("/result/content/0/text")
        .and_then(Value::as_str);
    let payload = first_text.and_then(|text| serde_json::from_str::<Value>(text).ok());
    let token_cost = payload.as_ref().and_then(extract_token_cost);
    let diagnostic_kinds = payload
        .as_ref()
        .map(extract_diagnostic_kinds)
        .unwrap_or_default();

    let error_detail = if is_error {
        Some(
            first_text
                .unwrap_or("tool returned isError=true without text")
                .chars()
                .take(400)
                .collect(),
        )
    } else {
        None
    };

    CallOutcome {
        wall_ms,
        cpu_ms,
        pre,
        post,
        wire_bytes,
        token_cost,
        rpc_ok: !is_error,
        error_detail,
        payload,
        diagnostic_kinds,
    }
}

fn extract_token_cost(payload: &Value) -> Option<u64> {
    payload
        .get("token_cost")
        .and_then(Value::as_u64)
        .or_else(|| payload.pointer("/data/token_cost").and_then(Value::as_u64))
}

fn extract_diagnostic_kinds(payload: &Value) -> Vec<String> {
    let mut kinds = Vec::new();
    for ptr in ["/diagnostics", "/data/diagnostics"] {
        if let Some(arr) = payload.pointer(ptr).and_then(Value::as_array) {
            for item in arr {
                if let Some(kind) = item.get("kind").and_then(Value::as_str) {
                    let owned = kind.to_owned();
                    if !kinds.contains(&owned) {
                        kinds.push(owned);
                    }
                }
            }
        }
    }
    kinds
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

/// Construct a failing `CaseReport` when a bounded request times out or disconnects.
pub fn timeout_case_report(
    spec: &CaseSpec<'_>,
    elapsed_ms: f64,
    pre: ProcSample,
    post: ProcSample,
    peak_hwm_kib: u64,
    err: &anyhow::Error,
) -> CaseReport {
    let elapsed_ms = round2(elapsed_ms);
    CaseReport {
        id: spec.id.to_owned(),
        tool: spec.tool.to_owned(),
        sla_tier: spec.sla_tier,
        warm_iters: 0,
        cold_ms: elapsed_ms,
        warm_p50_ms: elapsed_ms,
        warm_p95_ms: elapsed_ms,
        warm_max_ms: elapsed_ms,
        cpu_cold_ms: 0.0,
        cpu_warm_avg_ms: 0.0,
        rss_before_kib: pre.vm_rss_kib,
        rss_after_kib: post.vm_rss_kib,
        rss_delta_kib: (post.vm_rss_kib as i64) - (pre.vm_rss_kib as i64),
        hwm_kib: peak_hwm_kib,
        pss_kib: post.pss_kib,
        rss_anon_kib: post.rss_anon_kib,
        wire_bytes: 0,
        token_cost: None,
        rpc_ok: false,
        error_detail: Some(err.to_string()),
        diagnostic_kinds: Vec::new(),
        sla_verdict: SlaSeverity::High,
        sla_reasons: vec![format!("bounded call failed/timed out: {err}")],
        note: spec.note.clone(),
    }
}
