// rmc-boundary: test-tooling
//! Capture the real MCP tool catalog and run named request cases over stdio.
//!
//! This is an operator example, not a test. It starts the built `rust-code-mcp`
//! binary as a child process, uses the normal MCP client handshake, saves every
//! advertised schema, calls `tool_schema` for every registered tool, and then
//! runs the optional cases file. Unless `--allow-mutations` is passed, the runner
//! inspects the child's advertised tools before dispatching cases and refuses to
//! run any write-capable case (`act`, `act_edit`, `recover_workspace`, or any
//! tool annotated `read_only_hint = false`).
//!
//! Grading rules for a case:
//!
//! - A tool result is graded with `expect.tool_error`, `expect.status_any_of`,
//!   `expect.required_pointers`, and `expect.forbidden_pointers`.
//! - A JSON-RPC rejection is graded with `expect.rpc_error_codes`; it passes
//!   only when the server code is listed. An unexpected rejection, a wrong
//!   code, or a tool result for a case that expects a rejection all fail.
//! - `expect.message_contains` requires every listed substring in the observed
//!   rejection message plus data, or in the saved tool response.
//! - A transport failure (timeout, disconnect, malformed frame, server exit)
//!   always fails, whatever the case expects.
//!
//! With `--coverage-rules` the run also grades branch coverage. Every recorded
//! enum/union branch must match one rule that gives it a state and a saved
//! evidence file:
//!
//! - `covered`: real calls exercised the branch; `proven_choices` names them.
//! - `schema_only`: the branch is captured from the live schema but no call has
//!   exercised it yet; the reason says what is still missing.
//! - `deferred`: the branch cannot be proven now; the reason says why.
//!
//! An unmatched branch, a missing evidence file, a `covered` rule with no
//! proven choice, or a proven choice the branch does not offer fails the run.
//!
//! With `--golden FILE_OR_DIR` every case is also graded by its golden value
//! checks: answer facts frozen per case name in separate files (see the
//! `golden` module). A case then ends `pass`, `fail`, `known_fail` (it fails
//! only checks that a listed known defect explains) or `unexpected_pass` (a
//! listed known defect no longer fails: remove its marker). The run fails on a
//! plain failure or an unexpected pass, never on a known failure.
//!
//! With `--regrade SAVED_OUTPUT` no server is started: the saved responses of an
//! earlier run are graded again, so goldens can be checked without new calls.

#[path = "mcp_tool_matrix/golden.rs"]
mod golden;
#[cfg(test)]
#[path = "mcp_tool_matrix/golden_tests.rs"]
mod golden_tests;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use golden::{GoldenEntry, GoldenSet, GoldenState, Outcome};
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, ErrorData, JsonObject, Tool},
    service::ServiceError,
    transport::TokioChildProcess,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

const FORMAT_VERSION: u32 = 1;
const WRITE_CAPABLE_TOOLS: &[&str] = &["act", "act_edit", "recover_workspace"];

#[derive(Debug)]
struct Args {
    workspace: PathBuf,
    output: PathBuf,
    artifact_root: PathBuf,
    server: PathBuf,
    cases: Option<PathBuf>,
    coverage_rules: Option<PathBuf>,
    /// Golden value checks: one file, or a directory of `*.json` files.
    golden: Option<PathBuf>,
    /// Grade the saved responses of this earlier output directory; start no server.
    regrade: Option<PathBuf>,
    timeout: Duration,
    allow_mutations: bool,
    skip_schema_calls: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseFile {
    version: u32,
    cases: Vec<MatrixCase>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MatrixCase {
    name: String,
    tool: String,
    /// One sentence that says what the case tests; copied to `result.json`.
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    arguments: JsonObject,
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    expect: CaseExpectation,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseExpectation {
    #[serde(default)]
    tool_error: Option<bool>,
    #[serde(default)]
    status_any_of: Vec<String>,
    #[serde(default)]
    required_pointers: Vec<String>,
    #[serde(default)]
    forbidden_pointers: Vec<String>,
    /// JSON-RPC error codes that are an acceptable answer for this request.
    #[serde(default)]
    rpc_error_codes: Vec<i32>,
    /// Substrings every observed rejection message or response must contain.
    #[serde(default)]
    message_contains: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SchemaBranch {
    tool: String,
    pointer: String,
    kind: String,
    choices: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CoverageRuleFile {
    version: u32,
    rules: Vec<CoverageRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CoverageRule {
    /// Tool this rule grades; every tool when omitted.
    #[serde(default)]
    tool: Option<String>,
    /// Branch pointer prefix this rule grades; every pointer when omitted.
    #[serde(default)]
    pointer_prefix: Option<String>,
    state: CoverageState,
    /// Saved evidence file, absolute or relative to the workspace root.
    evidence: String,
    /// Choices the evidence exercised; required for `covered`.
    #[serde(default)]
    proven_choices: Vec<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum CoverageState {
    Covered,
    SchemaOnly,
    Deferred,
}

#[derive(Debug, Serialize)]
struct BranchCoverage {
    tool: String,
    pointer: String,
    kind: String,
    choices: Vec<String>,
    state: Option<CoverageState>,
    proven_choices: Vec<String>,
    evidence: Option<String>,
    reason: Option<String>,
    failures: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SchemaCheck {
    tool: String,
    pass: bool,
    elapsed_ms: u128,
    listed_schema_matches_tool_schema: bool,
    failures: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CaseResult {
    name: String,
    tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// True only for the outcome `pass`.
    pass: bool,
    outcome: Outcome,
    elapsed_ms: u128,
    /// True when the request reached the server and produced a JSON-RPC
    /// response, whether that response was a result or a structured error.
    transport_ok: bool,
    tool_error: Option<bool>,
    rpc_error_code: Option<i32>,
    status: Option<String>,
    /// Failures that fail the run: transport, `expect` and untagged golden checks.
    failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    known_defect: Vec<String>,
    /// Failures that a listed known defect explains.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    known_failures: Vec<String>,
    /// Listed known defects that no longer fail: their markers must go.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    defects_now_passing: Vec<String>,
    golden: GoldenState,
    golden_checks: usize,
}

#[derive(Debug, Serialize)]
struct RunSummary {
    format_version: u32,
    workspace: String,
    server: String,
    artifact_root: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    regraded_from: Option<String>,
    read_only: bool,
    child_write_capable_tools: Vec<String>,
    advertised_tools: usize,
    schema_branches: usize,
    schema_checks: usize,
    schema_checks_passed: usize,
    cases: usize,
    /// Cases with the outcome `pass`.
    cases_passed: usize,
    cases_failed: usize,
    cases_known_failing: usize,
    cases_unexpected_pass: usize,
    golden_checked: usize,
    golden_unknown: usize,
    /// Cases that no golden entry names, when goldens were loaded.
    golden_missing: usize,
    /// Golden entries that name no case of this run.
    golden_unmatched: usize,
    branch_coverage_covered: usize,
    branch_coverage_schema_only: usize,
    branch_coverage_deferred: usize,
    branch_coverage_failed: usize,
    elapsed_ms: u128,
}

/// The case counts of a run, by outcome and by golden state.
#[derive(Debug, Default, PartialEq, Eq)]
struct CaseCounts {
    passed: usize,
    failed: usize,
    known_failing: usize,
    unexpected_pass: usize,
    golden_checked: usize,
    golden_unknown: usize,
    golden_missing: usize,
    golden_unmatched: usize,
}

impl CaseCounts {
    fn of(cases: &[CaseResult], goldens: Option<&GoldenSet>) -> Self {
        let mut counts = Self::default();
        for case in cases {
            match case.outcome {
                Outcome::Pass => counts.passed += 1,
                Outcome::Fail => counts.failed += 1,
                Outcome::KnownFail => counts.known_failing += 1,
                Outcome::UnexpectedPass => counts.unexpected_pass += 1,
            }
            match case.golden {
                GoldenState::Checked => counts.golden_checked += 1,
                GoldenState::Unknown => counts.golden_unknown += 1,
                GoldenState::None if goldens.is_some() => counts.golden_missing += 1,
                GoldenState::None => {}
            }
        }
        if let Some(goldens) = goldens {
            let names: std::collections::BTreeSet<&str> =
                cases.iter().map(|case| case.name.as_str()).collect();
            counts.golden_unmatched = goldens
                .keys()
                .filter(|name| !names.contains(name.as_str()))
                .count();
        }
        counts
    }

    /// A plain failure or an unexpected pass fails the run; a known failure does not.
    fn run_fails(&self) -> bool {
        self.failed != 0 || self.unexpected_pass != 0
    }

    fn console_line(&self, total: usize, goldens_loaded: bool) -> String {
        let mut line = format!(
            "cases={total} passed={} failed={} known_failing={} unexpected_pass={}",
            self.passed, self.failed, self.known_failing, self.unexpected_pass
        );
        if goldens_loaded {
            line.push_str(&format!(
                " golden_checked={} golden_unknown={} golden_missing={} golden_unmatched={}",
                self.golden_checked,
                self.golden_unknown,
                self.golden_missing,
                self.golden_unmatched
            ));
        }
        line
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse()?;
    if let Some(saved) = &args.regrade {
        return regrade(&args, saved);
    }
    let started = Instant::now();
    prepare_output(&args.output)?;
    let goldens = load_golden_arg(&args)?;
    fs::create_dir_all(&args.artifact_root)
        .with_context(|| format!("create artifact root {}", args.artifact_root.display()))?;

    let mut command = tokio::process::Command::new(&args.server);
    command
        .arg("--artifact-root")
        .arg(&args.artifact_root)
        .current_dir(&args.workspace)
        .env("RMC_BACKGROUND_SYNC", "0")
        .env("RUST_LOG", "warn");

    let (transport, stderr) = TokioChildProcess::builder(command)
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start MCP server {}", args.server.display()))?;
    let mut stderr = stderr.context("MCP child stderr was not captured")?;
    let stderr_task = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).await?;
        Ok::<Vec<u8>, std::io::Error>(bytes)
    });

    let client = ().serve(transport).await.context("initialize MCP client")?;
    let tools = tokio::time::timeout(args.timeout, client.list_all_tools())
        .await
        .context("tools/list timed out")??;
    let cases = load_cases(args.cases.as_deref())?;
    let advertised_write_tools =
        match enforce_read_only_policy(args.allow_mutations, &tools, &cases) {
            Ok(write_tools) => write_tools,
            Err(error) => {
                let _ = client.cancel().await;
                let _ = stderr_task.await;
                return Err(error);
            }
        };
    write_json(&args.output.join("catalog.json"), &tools)?;

    let branches = schema_branches(&tools)?;
    write_json(&args.output.join("schema-branches.json"), &branches)?;

    let schema_checks = if args.skip_schema_calls {
        Vec::new()
    } else {
        run_schema_checks(&client, &tools, &args).await?
    };

    let known_tools: std::collections::BTreeMap<&str, &Tool> = tools
        .iter()
        .map(|tool| (tool.name.as_ref(), tool))
        .collect();
    let mut case_results = Vec::with_capacity(cases.len());
    for (index, case) in cases.iter().enumerate() {
        let entry = goldens.as_ref().and_then(|set| set.get(&case.name));
        case_results.push(run_case(&client, case, index, entry, &known_tools, &args).await?);
    }

    let coverage = grade_branch_coverage(&branches, args.coverage_rules.as_deref(), &args)?;
    if !coverage.is_empty() {
        write_json(&args.output.join("branch-coverage.json"), &coverage)?;
    }

    let counts = CaseCounts::of(&case_results, goldens.as_ref());
    let summary = RunSummary {
        format_version: FORMAT_VERSION,
        workspace: args.workspace.display().to_string(),
        server: args.server.display().to_string(),
        artifact_root: args.artifact_root.display().to_string(),
        regraded_from: None,
        read_only: !args.allow_mutations && advertised_write_tools.is_empty(),
        child_write_capable_tools: advertised_write_tools,
        advertised_tools: tools.len(),
        schema_branches: branches.len(),
        schema_checks: schema_checks.len(),
        schema_checks_passed: schema_checks.iter().filter(|check| check.pass).count(),
        cases: case_results.len(),
        cases_passed: counts.passed,
        cases_failed: counts.failed,
        cases_known_failing: counts.known_failing,
        cases_unexpected_pass: counts.unexpected_pass,
        golden_checked: counts.golden_checked,
        golden_unknown: counts.golden_unknown,
        golden_missing: counts.golden_missing,
        golden_unmatched: counts.golden_unmatched,
        branch_coverage_covered: count_state(&coverage, CoverageState::Covered),
        branch_coverage_schema_only: count_state(&coverage, CoverageState::SchemaOnly),
        branch_coverage_deferred: count_state(&coverage, CoverageState::Deferred),
        branch_coverage_failed: coverage
            .iter()
            .filter(|row| !row.failures.is_empty())
            .count(),
        elapsed_ms: started.elapsed().as_millis(),
    };
    write_json(&args.output.join("schema-checks.json"), &schema_checks)?;
    write_json(&args.output.join("case-results.json"), &case_results)?;
    write_json(&args.output.join("summary.json"), &summary)?;
    write_text(
        &args.output.join("summary.md"),
        &summary_markdown(&summary, &schema_checks, &case_results, &coverage),
    )?;

    let cancel_result = client.cancel().await;
    let stderr_bytes = stderr_task.await.context("join MCP stderr capture")??;
    write_text(
        &args.output.join("server.stderr.log"),
        &String::from_utf8_lossy(&stderr_bytes),
    )?;
    cancel_result.context("stop MCP client")?;

    println!("matrix output: {}", args.output.display());
    println!(
        "tools={} schema_checks={}/{} cases={}/{} elapsed_ms={}",
        summary.advertised_tools,
        summary.schema_checks_passed,
        summary.schema_checks,
        summary.cases_passed,
        summary.cases,
        summary.elapsed_ms,
    );
    println!("{}", counts.console_line(summary.cases, goldens.is_some()));
    if !coverage.is_empty() {
        println!(
            "branch_coverage: covered={} schema_only={} deferred={} failed={} of {}",
            summary.branch_coverage_covered,
            summary.branch_coverage_schema_only,
            summary.branch_coverage_deferred,
            summary.branch_coverage_failed,
            summary.schema_branches,
        );
    }
    if summary.schema_checks_passed != summary.schema_checks
        || counts.run_fails()
        || summary.branch_coverage_failed != 0
    {
        bail!("matrix completed with failures; inspect summary.md");
    }
    Ok(())
}

fn load_golden_arg(args: &Args) -> Result<Option<GoldenSet>> {
    let Some(path) = args.golden.as_deref() else {
        return Ok(None);
    };
    let set = golden::load_goldens(path)?;
    check_golden_expects(&set)?;
    Ok(Some(set))
}

/// A golden `expect` must parse as a case `expect`, with no unknown field.
fn check_golden_expects(set: &GoldenSet) -> Result<()> {
    for (name, entry) in set {
        if let Some(expect) = &entry.expect {
            serde_json::from_value::<CaseExpectation>(expect.clone())
                .with_context(|| format!("golden `{name}`: invalid `expect`"))?;
        }
    }
    Ok(())
}

/// Grade the saved responses of an earlier run again, with the current cases and goldens.
///
/// No server is started and no tool is called. A case is matched to its saved directory by
/// the `name` in the saved `result.json`; a case with no saved response fails.
fn regrade(args: &Args, saved: &Path) -> Result<()> {
    let started = Instant::now();
    prepare_output(&args.output)?;
    let cases = load_cases(args.cases.as_deref())?;
    let goldens = load_golden_arg(args)?;
    let saved_dirs = saved_case_dirs(saved)?;
    let mut case_results = Vec::with_capacity(cases.len());
    for (index, case) in cases.iter().enumerate() {
        let case_dir =
            args.output
                .join("cases")
                .join(format!("{:03}-{}", index + 1, safe_name(&case.name)));
        fs::create_dir_all(&case_dir)?;
        let entry = goldens.as_ref().and_then(|set| set.get(&case.name));
        let (observed, elapsed_ms) = match saved_dirs.get(&case.name) {
            Some(dir) => {
                for file in ["request.json", "response.json"] {
                    if dir.join(file).exists() {
                        fs::copy(dir.join(file), case_dir.join(file))
                            .with_context(|| format!("copy {}", dir.join(file).display()))?;
                    }
                }
                let response: Value = serde_json::from_slice(
                    &fs::read(dir.join("response.json"))
                        .with_context(|| format!("read {}", dir.display()))?,
                )?;
                let elapsed = fs::read(dir.join("result.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .and_then(|result| result.get("elapsed_ms").and_then(Value::as_u64))
                    .unwrap_or_default();
                (observed_from_saved(&response), u128::from(elapsed))
            }
            None => (
                Observed::Transport(format!("no saved response in {}", saved.display())),
                0,
            ),
        };
        let result = grade_case(case, entry, &observed, elapsed_ms);
        write_json(&case_dir.join("result.json"), &result)?;
        case_results.push(result);
    }
    let counts = CaseCounts::of(&case_results, goldens.as_ref());
    let summary = RunSummary {
        format_version: FORMAT_VERSION,
        workspace: args.workspace.display().to_string(),
        server: String::new(),
        artifact_root: String::new(),
        regraded_from: Some(saved.display().to_string()),
        read_only: true,
        child_write_capable_tools: Vec::new(),
        advertised_tools: 0,
        schema_branches: 0,
        schema_checks: 0,
        schema_checks_passed: 0,
        cases: case_results.len(),
        cases_passed: counts.passed,
        cases_failed: counts.failed,
        cases_known_failing: counts.known_failing,
        cases_unexpected_pass: counts.unexpected_pass,
        golden_checked: counts.golden_checked,
        golden_unknown: counts.golden_unknown,
        golden_missing: counts.golden_missing,
        golden_unmatched: counts.golden_unmatched,
        branch_coverage_covered: 0,
        branch_coverage_schema_only: 0,
        branch_coverage_deferred: 0,
        branch_coverage_failed: 0,
        elapsed_ms: started.elapsed().as_millis(),
    };
    write_json(&args.output.join("case-results.json"), &case_results)?;
    write_json(&args.output.join("summary.json"), &summary)?;
    write_text(
        &args.output.join("summary.md"),
        &summary_markdown(&summary, &[], &case_results, &[]),
    )?;
    println!(
        "matrix output: {} (regraded from {})",
        args.output.display(),
        saved.display()
    );
    println!("{}", counts.console_line(summary.cases, goldens.is_some()));
    if counts.run_fails() {
        bail!("regrade completed with failures; inspect summary.md");
    }
    Ok(())
}

/// Map each case name of a saved run to its case directory, by the saved `result.json`.
fn saved_case_dirs(saved: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let root = saved.join("cases");
    let mut dirs = BTreeMap::new();
    for entry in fs::read_dir(&root).with_context(|| format!("read {}", root.display()))? {
        let dir = entry?.path();
        let Some(result) = fs::read(dir.join("result.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        else {
            continue;
        };
        if let Some(name) = result.get("name").and_then(Value::as_str) {
            dirs.insert(name.to_string(), dir);
        }
    }
    Ok(dirs)
}

impl Args {
    fn parse() -> Result<Self> {
        let mut workspace = None;
        let mut output = None;
        let mut artifact_root = None;
        let mut server = None;
        let mut cases = None;
        let mut coverage_rules = None;
        let mut golden = None;
        let mut regrade = None;
        let mut timeout_secs = 120u64;
        let mut allow_mutations = false;
        let mut skip_schema_calls = false;
        let mut argv = std::env::args_os().skip(1);
        while let Some(raw) = argv.next() {
            let flag = raw.to_string_lossy();
            match flag.as_ref() {
                "--workspace" => workspace = Some(path_arg(&mut argv, "--workspace")?),
                "--output" => output = Some(path_arg(&mut argv, "--output")?),
                "--artifact-root" => artifact_root = Some(path_arg(&mut argv, "--artifact-root")?),
                "--server" => server = Some(path_arg(&mut argv, "--server")?),
                "--cases" => cases = Some(path_arg(&mut argv, "--cases")?),
                "--coverage-rules" => {
                    coverage_rules = Some(path_arg(&mut argv, "--coverage-rules")?)
                }
                "--golden" => golden = Some(path_arg(&mut argv, "--golden")?),
                "--regrade" => regrade = Some(path_arg(&mut argv, "--regrade")?),
                "--timeout-secs" => {
                    timeout_secs = argv
                        .next()
                        .context("--timeout-secs requires a positive integer")?
                        .to_string_lossy()
                        .parse()
                        .context("invalid --timeout-secs")?;
                    if timeout_secs == 0 {
                        bail!("--timeout-secs must be at least 1");
                    }
                }
                "--allow-mutations" => allow_mutations = true,
                "--skip-schema-calls" => skip_schema_calls = true,
                "-h" | "--help" => {
                    print_usage();
                    std::process::exit(0);
                }
                other => bail!("unknown argument `{other}`"),
            }
        }
        let output = output.context("missing --output")?;
        if regrade.is_some() {
            // A regrade starts no server: the workspace is only echoed, and the artifact root
            // and the server binary are not used.
            return Ok(Self {
                workspace: workspace.unwrap_or_default(),
                output,
                artifact_root: artifact_root.unwrap_or_default(),
                server: server.unwrap_or_default(),
                cases: Some(cases.context("--regrade needs --cases")?),
                coverage_rules,
                golden,
                regrade,
                timeout: Duration::from_secs(timeout_secs),
                allow_mutations,
                skip_schema_calls,
            });
        }
        let workspace = workspace.context("missing --workspace")?.canonicalize()?;
        let server = server.unwrap_or(default_server_path()?).canonicalize()?;
        let artifact_root = artifact_root.context("missing --artifact-root")?;
        if artifact_root == workspace {
            bail!("artifact root must not be the workspace root");
        }
        Ok(Self {
            workspace,
            output,
            artifact_root,
            server,
            cases,
            coverage_rules,
            golden,
            regrade,
            timeout: Duration::from_secs(timeout_secs),
            allow_mutations,
            skip_schema_calls,
        })
    }
}

fn path_arg(argv: &mut impl Iterator<Item = std::ffi::OsString>, flag: &str) -> Result<PathBuf> {
    argv.next()
        .map(PathBuf::from)
        .with_context(|| format!("{flag} requires a path"))
}

fn default_server_path() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let profile = exe
        .parent()
        .and_then(Path::parent)
        .context("locate Cargo target profile")?;
    Ok(profile.join(format!("rust-code-mcp{}", std::env::consts::EXE_SUFFIX)))
}

fn print_usage() {
    eprintln!(
        "Usage: mcp_tool_matrix --workspace PATH --output EMPTY_DIR --artifact-root PATH \\\n+         [--server PATH] [--cases FILE] [--coverage-rules FILE] [--golden FILE_OR_DIR] \\\n+         [--timeout-secs N] [--allow-mutations] [--skip-schema-calls]\n+       mcp_tool_matrix --regrade SAVED_OUTPUT --cases FILE --output EMPTY_DIR \\\n+         [--golden FILE_OR_DIR] [--workspace PATH]"
    );
}

fn prepare_output(path: &Path) -> Result<()> {
    if path.exists() {
        if !path.is_dir() {
            bail!("output is not a directory: {}", path.display());
        }
        if fs::read_dir(path)?.next().is_some() {
            bail!("output directory must be empty: {}", path.display());
        }
    } else {
        fs::create_dir_all(path)?;
    }
    Ok(())
}

fn load_cases(path: Option<&Path>) -> Result<Vec<MatrixCase>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let bytes = fs::read(path).with_context(|| format!("read cases {}", path.display()))?;
    let file: CaseFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse cases {}", path.display()))?;
    if file.version != FORMAT_VERSION {
        bail!(
            "case version {} is unsupported; expected {FORMAT_VERSION}",
            file.version
        );
    }
    Ok(file.cases)
}

async fn run_schema_checks<S>(
    client: &rmcp::service::RunningService<rmcp::RoleClient, S>,
    tools: &[Tool],
    args: &Args,
) -> Result<Vec<SchemaCheck>>
where
    S: rmcp::service::Service<rmcp::RoleClient>,
{
    let schema_dir = args.output.join("schemas");
    fs::create_dir_all(&schema_dir)?;
    let mut checks = Vec::with_capacity(tools.len());
    for tool in tools {
        let started = Instant::now();
        let request = CallToolRequestParams::new(Cow::Borrowed("tool_schema"))
            .with_arguments(json!({ "name": tool.name }).as_object().unwrap().clone());
        let response = tokio::time::timeout(args.timeout, client.call_tool(request)).await;
        let mut failures = Vec::new();
        let mut matches = false;
        let saved = match response {
            Err(_) => {
                failures.push("tool_schema call timed out".to_string());
                json!({ "timeout": true })
            }
            Ok(Err(error)) => {
                failures.push(format!("tool_schema transport error: {error}"));
                json!({ "transport_error": error.to_string() })
            }
            Ok(Ok(result)) => {
                let response_value = serde_json::to_value(&result)?;
                if result.is_error.unwrap_or(false) {
                    failures.push("tool_schema returned isError=true".to_string());
                }
                if let Some(payload) = extract_payload(&response_value) {
                    let listed = serde_json::to_value(tool.input_schema.as_ref())?;
                    // On-point slice 6b (proposal 12, schema diet): `tools/list` may send the lean
                    // form of the tool_schema schema: every option that it lists is an option of
                    // the full schema.
                    let full = payload.get("input_schema").cloned().unwrap_or_default();
                    matches =
                        full == listed || property_names(&listed).is_subset(&property_names(&full));
                    if !matches {
                        failures
                            .push("tools/list and tool_schema input schemas differ".to_string());
                    }
                } else {
                    failures.push("tool_schema response has no JSON payload".to_string());
                }
                response_value
            }
        };
        write_json(
            &schema_dir.join(format!("{}.json", safe_name(tool.name.as_ref()))),
            &json!({
                "listed_tool": tool,
                "tool_schema_response": saved,
                "listed_schema_matches_tool_schema": matches,
            }),
        )?;
        checks.push(SchemaCheck {
            tool: tool.name.to_string(),
            pass: failures.is_empty(),
            elapsed_ms: started.elapsed().as_millis(),
            listed_schema_matches_tool_schema: matches,
            failures,
        });
    }
    Ok(checks)
}

/// Every property name of a JSON schema (the keys of every `properties` object in it).
fn property_names(schema: &Value) -> std::collections::BTreeSet<String> {
    let mut names = std::collections::BTreeSet::new();
    let mut stack = vec![schema];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(object) => {
                if let Some(Value::Object(properties)) = object.get("properties") {
                    names.extend(properties.keys().cloned());
                }
                stack.extend(object.values());
            }
            Value::Array(items) => stack.extend(items.iter()),
            _ => {}
        }
    }
    names
}

fn is_write_capable_tool(name: &str, tool: Option<&Tool>) -> bool {
    WRITE_CAPABLE_TOOLS.contains(&name)
        || tool
            .and_then(|entry| entry.annotations.as_ref())
            .and_then(|annotations| annotations.read_only_hint)
            == Some(false)
}

fn enforce_read_only_policy(
    allow_mutations: bool,
    tools: &[Tool],
    cases: &[MatrixCase],
) -> Result<Vec<String>> {
    let mut advertised_write_tools: Vec<String> = tools
        .iter()
        .filter(|tool| is_write_capable_tool(tool.name.as_ref(), Some(tool)))
        .map(|tool| tool.name.to_string())
        .collect();
    advertised_write_tools.sort();
    advertised_write_tools.dedup();
    if allow_mutations {
        return Ok(advertised_write_tools);
    }
    let tool_map: std::collections::BTreeMap<&str, &Tool> = tools
        .iter()
        .map(|tool| (tool.name.as_ref(), tool))
        .collect();
    let blocked_cases: Vec<String> = cases
        .iter()
        .filter(|case| is_write_capable_tool(&case.tool, tool_map.get(case.tool.as_str()).copied()))
        .map(|case| format!("{} ({})", case.name, case.tool))
        .collect();
    if !blocked_cases.is_empty() {
        bail!(
            "refusing to run write-capable cases without --allow-mutations: [{}] \
             (child advertised write-capable tools: {:?}); pass --allow-mutations to opt in",
            blocked_cases.join(", "),
            advertised_write_tools,
        );
    }
    Ok(advertised_write_tools)
}

async fn run_case<S>(
    client: &rmcp::service::RunningService<rmcp::RoleClient, S>,
    case: &MatrixCase,
    index: usize,
    golden: Option<&GoldenEntry>,
    known_tools: &std::collections::BTreeMap<&str, &Tool>,
    args: &Args,
) -> Result<CaseResult>
where
    S: rmcp::service::Service<rmcp::RoleClient>,
{
    let advertised = known_tools.get(case.tool.as_str()).copied();
    if !args.allow_mutations && is_write_capable_tool(&case.tool, advertised) {
        bail!(
            "refusing to dispatch write-capable case `{}` (`{}`) without --allow-mutations",
            case.name,
            case.tool,
        );
    }
    let case_dir =
        args.output
            .join("cases")
            .join(format!("{:03}-{}", index + 1, safe_name(&case.name)));
    fs::create_dir_all(&case_dir)?;
    let arguments = expand_object(&case.arguments, args);
    write_json(
        &case_dir.join("request.json"),
        &json!({ "name": case.tool, "arguments": arguments }),
    )?;
    let started = Instant::now();
    if advertised.is_none() {
        let observed = Observed::Transport(format!("tool `{}` is not advertised", case.tool));
        let result = grade_case(case, golden, &observed, started.elapsed().as_millis());
        write_json(&case_dir.join("result.json"), &result)?;
        return Ok(result);
    }
    let timeout = Duration::from_secs(case.timeout_secs.unwrap_or(args.timeout.as_secs()));
    let response = tokio::time::timeout(
        timeout,
        client.call_tool(
            CallToolRequestParams::new(Cow::Owned(case.tool.clone())).with_arguments(arguments),
        ),
    )
    .await;
    let observed = match response {
        Err(_) => {
            write_json(&case_dir.join("response.json"), &json!({ "timeout": true }))?;
            Observed::Transport(format!("tool call timed out after {}s", timeout.as_secs()))
        }
        Ok(Err(error)) => match rpc_rejection(&error) {
            Some(rejection) => {
                // The record keeps the error as the wire sends it: rmcp leaves `data` out when
                // the server gives none, so the record has no `"data": null`.
                let mut error = json!({
                    "code": rejection.code.0,
                    "message": rejection.message,
                });
                if let Some(data) = &rejection.data {
                    error["data"] = data.clone();
                }
                let record = json!({ "rpc_error": error });
                write_json(&case_dir.join("response.json"), &record)?;
                Observed::Rpc {
                    code: rejection.code.0,
                    message: rejection.message.to_string(),
                    data: rejection.data.clone(),
                }
            }
            None => {
                write_json(
                    &case_dir.join("response.json"),
                    &json!({ "transport_failure": error.to_string() }),
                )?;
                Observed::Transport(format!("transport failure: {error}"))
            }
        },
        Ok(Ok(result)) => {
            let response_value = serde_json::to_value(&result)?;
            write_json(&case_dir.join("response.json"), &response_value)?;
            Observed::Tool {
                tool_error: result.is_error.unwrap_or(false),
                response: response_value,
            }
        }
    };
    let result = grade_case(case, golden, &observed, started.elapsed().as_millis());
    write_json(&case_dir.join("result.json"), &result)?;
    Ok(result)
}

/// What one call produced, live or as saved in `response.json`.
#[derive(Debug, Clone, PartialEq)]
enum Observed {
    /// No JSON-RPC response: a timeout, a transport failure, or a tool that is not advertised.
    Transport(String),
    /// A structured JSON-RPC rejection.
    Rpc {
        code: i32,
        message: String,
        data: Option<Value>,
    },
    /// A tool result, as the whole saved `CallToolResult` value.
    Tool { tool_error: bool, response: Value },
}

/// Read a saved `response.json` record back into what the call produced.
fn observed_from_saved(saved: &Value) -> Observed {
    if saved.get("timeout").is_some() {
        return Observed::Transport("tool call timed out (saved run)".to_string());
    }
    if let Some(text) = saved.get("transport_failure") {
        return Observed::Transport(format!("transport failure: {}", value_label(text)));
    }
    if let Some(error) = saved.get("rpc_error") {
        return Observed::Rpc {
            code: error
                .get("code")
                .and_then(Value::as_i64)
                .and_then(|code| i32::try_from(code).ok())
                .unwrap_or_default(),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            data: error.get("data").cloned(),
        };
    }
    Observed::Tool {
        tool_error: saved
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        response: saved.clone(),
    }
}

/// Grade one case: its `expect`, then its golden checks.
fn grade_case(
    case: &MatrixCase,
    golden: Option<&GoldenEntry>,
    observed: &Observed,
    elapsed_ms: u128,
) -> CaseResult {
    let mut expect_failures = Vec::new();
    // A golden `expect` replaces the case file's; its shape was checked when the goldens loaded.
    let replaced = golden
        .and_then(|entry| entry.expect.as_ref())
        .and_then(|value| serde_json::from_value::<CaseExpectation>(value.clone()).ok());
    let expect = replaced.as_ref().unwrap_or(&case.expect);
    let (transport_ok, tool_error, rpc_error_code, status, document) = match observed {
        Observed::Transport(text) => {
            expect_failures.push(text.clone());
            (false, None, None, None, Value::Null)
        }
        Observed::Rpc {
            code,
            message,
            data,
        } => {
            grade_rpc_error(*code, message, data.as_ref(), expect, &mut expect_failures);
            let document = golden::rpc_error_document(*code, message, data.as_ref());
            (true, None, Some(*code), None, document)
        }
        Observed::Tool {
            tool_error,
            response,
        } => {
            let status = grade_response(*tool_error, response, expect, &mut expect_failures);
            let document = extract_payload(response).unwrap_or(Value::Null);
            (true, Some(*tool_error), None, status, document)
        }
    };
    let grade = golden::grade(golden, transport_ok, expect_failures, &document);
    CaseResult {
        name: case.name.clone(),
        tool: case.tool.clone(),
        note: case.note.clone(),
        pass: grade.outcome == Outcome::Pass,
        outcome: grade.outcome,
        elapsed_ms,
        transport_ok,
        tool_error,
        rpc_error_code,
        status,
        failures: grade.failures,
        known_defect: golden
            .map(|entry| entry.known_defect.clone())
            .unwrap_or_default(),
        known_failures: grade.known_failures,
        defects_now_passing: grade.defects_now_passing,
        golden: grade.golden,
        golden_checks: grade.checks_run,
    }
}

/// Return the structured server rejection, or `None` for a transport failure.
///
/// A transport failure means the request never produced a JSON-RPC response:
/// a timeout, a closed or broken pipe, a malformed frame, or a server exit.
/// Those never pass, so they are kept apart from a graded rejection.
fn rpc_rejection(error: &ServiceError) -> Option<&ErrorData> {
    match error {
        ServiceError::McpError(rejection) => Some(rejection),
        _ => None,
    }
}

fn grade_rpc_error(
    code: i32,
    message: &str,
    data: Option<&Value>,
    expect: &CaseExpectation,
    failures: &mut Vec<String>,
) {
    if expect.rpc_error_codes.is_empty() {
        failures.push(format!("unexpected RPC error {code}: {message}"));
    } else if !expect.rpc_error_codes.contains(&code) {
        failures.push(format!(
            "expected RPC error code in {:?}, got {code}: {message}",
            expect.rpc_error_codes
        ));
    }
    let data = data.map(ToString::to_string).unwrap_or_default();
    grade_message_contains(expect, &format!("{message}{data}"), failures);
}

fn grade_message_contains(expect: &CaseExpectation, haystack: &str, failures: &mut Vec<String>) {
    for needle in &expect.message_contains {
        if !haystack.contains(needle.as_str()) {
            failures.push(format!("response text does not contain `{needle}`"));
        }
    }
}

fn grade_response(
    tool_error: bool,
    response_value: &Value,
    expect: &CaseExpectation,
    failures: &mut Vec<String>,
) -> Option<String> {
    if let Some(expected) = expect.tool_error
        && tool_error != expected
    {
        failures.push(format!("expected tool_error={expected}, got {tool_error}"));
    }
    if !expect.rpc_error_codes.is_empty() {
        failures.push(format!(
            "expected an RPC error in {:?}, got a tool result",
            expect.rpc_error_codes
        ));
    }
    grade_message_contains(expect, &response_value.to_string(), failures);
    let payload = extract_payload(response_value);
    // Envelope v2 (on-point slice 6a) sends the three status facts as an object: the record
    // keeps its compact JSON.
    let status = payload
        .as_ref()
        .and_then(|value| value.pointer("/status"))
        .map(|status| {
            status
                .as_str()
                .map_or_else(|| status.to_string(), str::to_string)
        });
    if !expect.status_any_of.is_empty()
        && !status
            .as_ref()
            .is_some_and(|value| expect.status_any_of.contains(value))
    {
        failures.push(format!(
            "expected status in {:?}, got {:?}",
            expect.status_any_of, status
        ));
    }
    for pointer in &expect.required_pointers {
        if payload
            .as_ref()
            .and_then(|value| value.pointer(pointer))
            .is_none()
        {
            failures.push(format!("missing payload pointer `{pointer}`"));
        }
    }
    for pointer in &expect.forbidden_pointers {
        if payload
            .as_ref()
            .and_then(|value| value.pointer(pointer))
            .is_some()
        {
            failures.push(format!("forbidden payload pointer `{pointer}` is present"));
        }
    }
    status
}

fn extract_payload(response: &Value) -> Option<Value> {
    if let Some(value) = response.get("structuredContent") {
        return Some(value.clone());
    }
    let text = response.pointer("/content/0/text")?.as_str()?;
    let mut payload: Value = serde_json::from_str(text).ok()?;
    let blocks: Vec<Option<&str>> = response
        .get("content")
        .and_then(Value::as_array)
        .map(|content| {
            content
                .iter()
                .map(|block| block.get("text").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    restore_source_blocks(&mut payload, &blocks);
    Some(payload)
}

/// On-point output format: the server sends a source text (a `show_body` body, a `workspace read`
/// content) in a plain-text block of its own after the JSON, under one `//` header line, and the
/// JSON names it by its index in `content` (`text_block`, `content_block`). The grade reads one
/// value, so each such text goes back into the payload, as `text` or `content`, without its
/// header: the golden checks stay as they were.
fn restore_source_blocks(value: &mut Value, blocks: &[Option<&str>]) {
    match value {
        Value::Object(object) => {
            for (field, block_key) in [("text", "text_block"), ("content", "content_block")] {
                let Some(index) = object.get(block_key).and_then(Value::as_u64) else {
                    continue;
                };
                let Some(Some(block)) = usize::try_from(index)
                    .ok()
                    .and_then(|index| blocks.get(index))
                else {
                    continue;
                };
                let text = block.split_once('\n').map_or("", |(_, rest)| rest);
                object.remove(block_key);
                object.insert(field.to_owned(), Value::String(text.to_owned()));
            }
            for member in object.values_mut() {
                restore_source_blocks(member, blocks);
            }
        }
        Value::Array(items) => {
            for item in items {
                restore_source_blocks(item, blocks);
            }
        }
        _ => {}
    }
}

/// The value at `pointer` in the saved payload of the earlier case `name` of this run.
fn earlier_case_value(args: &Args, name: &str, pointer: &str) -> Option<Value> {
    let suffix = format!("-{}", safe_name(name));
    let case_dir = fs::read_dir(args.output.join("cases"))
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| {
            path.file_name()
                .and_then(|file| file.to_str())
                .is_some_and(|file| file.ends_with(&suffix))
        })?;
    let response: Value =
        serde_json::from_slice(&fs::read(case_dir.join("response.json")).ok()?).ok()?;
    extract_payload(&response)?.pointer(pointer).cloned()
}

fn expand_object(object: &JsonObject, args: &Args) -> JsonObject {
    object
        .iter()
        .map(|(key, value)| (key.clone(), expand_value(value, args)))
        .collect()
}

fn expand_value(value: &Value, args: &Args) -> Value {
    match value {
        Value::String(text) if text == "$WORKSPACE" => {
            Value::String(args.workspace.display().to_string())
        }
        Value::String(text) if text == "$OUTPUT" => {
            Value::String(args.output.display().to_string())
        }
        Value::String(text) if text == "$ARTIFACT_ROOT" => {
            Value::String(args.artifact_root.display().to_string())
        }
        // `$FROM:<case name>:<JSON pointer>`: a value of the payload of an earlier case of this
        // run (for example the `next_cursor` of a first page), so that a later case continues
        // it in the same server process. A missing case or pointer gives null.
        Value::String(text) if text.starts_with("$FROM:") => text["$FROM:".len()..]
            .split_once(':')
            .and_then(|(name, pointer)| earlier_case_value(args, name, pointer))
            .unwrap_or(Value::Null),
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| expand_value(value, args))
                .collect(),
        ),
        Value::Object(object) => Value::Object(expand_object(object, args)),
        other => other.clone(),
    }
}

fn load_coverage_rules(path: Option<&Path>) -> Result<Option<Vec<CoverageRule>>> {
    let Some(path) = path else { return Ok(None) };
    let bytes =
        fs::read(path).with_context(|| format!("read coverage rules {}", path.display()))?;
    let file: CoverageRuleFile = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse coverage rules {}", path.display()))?;
    if file.version != FORMAT_VERSION {
        bail!(
            "coverage rule version {} is unsupported; expected {FORMAT_VERSION}",
            file.version
        );
    }
    Ok(Some(file.rules))
}

fn count_state(coverage: &[BranchCoverage], state: CoverageState) -> usize {
    coverage
        .iter()
        .filter(|row| row.state == Some(state))
        .count()
}

/// Link every recorded branch to a coverage state and a saved evidence file.
fn grade_branch_coverage(
    branches: &[SchemaBranch],
    rules_path: Option<&Path>,
    args: &Args,
) -> Result<Vec<BranchCoverage>> {
    let Some(rules) = load_coverage_rules(rules_path)? else {
        return Ok(Vec::new());
    };
    let mut coverage = Vec::with_capacity(branches.len());
    for branch in branches {
        let choices = choice_labels(&branch.kind, &branch.choices);
        let rule = rules.iter().find(|rule| {
            rule.tool.as_deref().is_none_or(|tool| tool == branch.tool)
                && rule
                    .pointer_prefix
                    .as_deref()
                    .is_none_or(|prefix| branch.pointer.starts_with(prefix))
        });
        let mut failures = Vec::new();
        let Some(rule) = rule else {
            failures.push("no coverage rule matches this branch".to_string());
            coverage.push(BranchCoverage {
                tool: branch.tool.clone(),
                pointer: branch.pointer.clone(),
                kind: branch.kind.clone(),
                choices,
                state: None,
                proven_choices: Vec::new(),
                evidence: None,
                reason: None,
                failures,
            });
            continue;
        };
        let evidence = args.workspace.join(&rule.evidence);
        if !evidence.exists() {
            failures.push(format!("evidence file `{}` does not exist", rule.evidence));
        }
        match rule.state {
            CoverageState::Covered if rule.proven_choices.is_empty() => {
                failures.push("a covered branch needs at least one proven choice".to_string());
            }
            CoverageState::SchemaOnly | CoverageState::Deferred
                if rule.reason.as_deref().unwrap_or_default().is_empty() =>
            {
                failures.push("a schema_only or deferred branch needs a reason".to_string());
            }
            _ => {}
        }
        for proven in &rule.proven_choices {
            if !choices.contains(proven) {
                failures.push(format!("`{proven}` is not a choice of this branch"));
            }
        }
        coverage.push(BranchCoverage {
            tool: branch.tool.clone(),
            pointer: branch.pointer.clone(),
            kind: branch.kind.clone(),
            choices,
            state: Some(rule.state),
            proven_choices: rule.proven_choices.clone(),
            evidence: Some(rule.evidence.clone()),
            reason: rule.reason.clone(),
            failures,
        });
    }
    Ok(coverage)
}

/// Name the choices of one branch so a rule can claim exact ones.
fn choice_labels(kind: &str, choices: &Value) -> Vec<String> {
    let mut labels = Vec::new();
    match kind {
        "enum" => push_value_labels(choices, &mut labels),
        "const" => labels.push(value_label(choices)),
        _ => {
            if let Some(values) = choices.as_array() {
                for schema in values {
                    push_schema_labels(schema, &mut labels);
                }
            }
        }
    }
    labels
}

fn push_value_labels(values: &Value, labels: &mut Vec<String>) {
    if let Some(values) = values.as_array() {
        labels.extend(values.iter().map(value_label));
    }
}

fn push_schema_labels(schema: &Value, labels: &mut Vec<String>) {
    if let Some(value) = schema.get("const") {
        labels.push(value_label(value));
        return;
    }
    if let Some(values) = schema.get("enum") {
        push_value_labels(values, labels);
        return;
    }
    if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        labels.push(
            reference
                .rsplit('/')
                .next()
                .unwrap_or(reference)
                .to_string(),
        );
        return;
    }
    for selector in ["verb", "mode", "lens", "kind", "step", "role", "direction"] {
        if let Some(value) = schema.pointer(&format!("/properties/{selector}/const")) {
            labels.push(value_label(value));
            return;
        }
    }
    labels.push(
        schema
            .get("type")
            .map(value_label)
            .unwrap_or_else(|| "unnamed".to_string()),
    );
}

fn value_label(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

fn schema_branches(tools: &[Tool]) -> Result<Vec<SchemaBranch>> {
    let mut branches = Vec::new();
    for tool in tools {
        let schema = serde_json::to_value(tool.input_schema.as_ref())?;
        walk_schema(tool.name.as_ref(), &schema, "", &mut branches);
    }
    Ok(branches)
}

fn walk_schema(tool: &str, value: &Value, pointer: &str, output: &mut Vec<SchemaBranch>) {
    let Some(object) = value.as_object() else {
        return;
    };
    for key in ["enum", "const", "oneOf", "anyOf", "allOf"] {
        if let Some(choices) = object.get(key) {
            output.push(SchemaBranch {
                tool: tool.to_string(),
                pointer: if pointer.is_empty() {
                    "/".to_string()
                } else {
                    pointer.to_string()
                },
                kind: key.to_string(),
                choices: choices.clone(),
            });
        }
    }
    for (key, child) in object {
        if matches!(key.as_str(), "enum" | "const") {
            continue;
        }
        let escaped = key.replace('~', "~0").replace('/', "~1");
        walk_schema(tool, child, &format!("{pointer}/{escaped}"), output);
    }
}

fn safe_name(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    cleaned.trim_matches('-').to_string()
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    write_text(path, &text)
}

fn write_text(path: &Path, text: &str) -> Result<()> {
    fs::write(path, redact_secrets(text)).with_context(|| format!("write {}", path.display()))
}

fn redact_secrets(text: &str) -> String {
    let mut redacted = text.to_string();
    if let Ok(secret) = std::env::var("OPENROUTER_API_KEY")
        && !secret.is_empty()
    {
        redacted = redacted.replace(&secret, "[REDACTED_OPENROUTER_API_KEY]");
    }
    let marker = "sk-or-v1-";
    while let Some(start) = redacted.find(marker) {
        let end = redacted[start..]
            .char_indices()
            .skip(marker.chars().count())
            .find_map(|(offset, ch)| {
                (!ch.is_ascii_alphanumeric() && ch != '-' && ch != '_').then_some(start + offset)
            })
            .unwrap_or(redacted.len());
        redacted.replace_range(start..end, "[REDACTED_OPENROUTER_TOKEN]");
    }
    redacted
}

fn summary_markdown(
    summary: &RunSummary,
    schemas: &[SchemaCheck],
    cases: &[CaseResult],
    coverage: &[BranchCoverage],
) -> String {
    let mut out = format!(
        "# MCP tool matrix\n\n{}- Tools: {}\n- Schema branches: {}\n- Schema checks: {}/{}\n- Cases: {}/{}\n- Outcomes: {} passed, {} failed, {} known-failing, {} unexpectedly passing\n- Golden: {} checked, {} unknown, {} missing, {} unmatched\n- Read-only: {}\n- Child write-capable tools: {}\n- Elapsed: {} ms\n\n",
        summary
            .regraded_from
            .as_ref()
            .map(|saved| format!("- Regraded from: `{saved}`\n"))
            .unwrap_or_default(),
        summary.advertised_tools,
        summary.schema_branches,
        summary.schema_checks_passed,
        summary.schema_checks,
        summary.cases_passed,
        summary.cases,
        summary.cases_passed,
        summary.cases_failed,
        summary.cases_known_failing,
        summary.cases_unexpected_pass,
        summary.golden_checked,
        summary.golden_unknown,
        summary.golden_missing,
        summary.golden_unmatched,
        summary.read_only,
        if summary.child_write_capable_tools.is_empty() {
            "none".to_string()
        } else {
            summary.child_write_capable_tools.join(", ")
        },
        summary.elapsed_ms,
    );
    out.push_str("## Schema failures\n\n");
    let failed_schemas: Vec<_> = schemas.iter().filter(|check| !check.pass).collect();
    if failed_schemas.is_empty() {
        out.push_str("None.\n\n");
    } else {
        for check in failed_schemas {
            out.push_str(&format!(
                "- `{}`: {}\n",
                check.tool,
                check.failures.join("; ")
            ));
        }
        out.push('\n');
    }
    if !coverage.is_empty() {
        out.push_str(&format!(
            "## Branch coverage\n\n- Covered: {}\n- Schema only: {}\n- Deferred: {}\n- Failed: {}\n\n",
            summary.branch_coverage_covered,
            summary.branch_coverage_schema_only,
            summary.branch_coverage_deferred,
            summary.branch_coverage_failed,
        ));
        for row in coverage.iter().filter(|row| !row.failures.is_empty()) {
            out.push_str(&format!(
                "- `{}` `{}`: {}\n",
                row.tool,
                row.pointer,
                row.failures.join("; ")
            ));
        }
        if summary.branch_coverage_failed != 0 {
            out.push('\n');
        }
    }
    out.push_str(
        "## Cases\n\n| Case | Tool | Result | ms | Notes |\n| --- | --- | --- | ---: | --- |\n",
    );
    for case in cases {
        let mut parts = case.failures.clone();
        if !case.defects_now_passing.is_empty() {
            parts.push(format!(
                "now passing, remove the marker: {}",
                case.defects_now_passing.join(", ")
            ));
        }
        parts.extend(case.known_failures.iter().cloned());
        let mut notes = parts.join("; ").replace('|', "\\|").replace('\n', " ");
        if let Some(code) = case.rpc_error_code
            && parts.is_empty()
        {
            notes = format!("expected RPC rejection {code}");
        }
        let outcome = match case.outcome {
            Outcome::Pass => "pass",
            Outcome::Fail => "fail",
            Outcome::KnownFail => "known_fail",
            Outcome::UnexpectedPass => "unexpected_pass",
        };
        out.push_str(&format!(
            "| `{}` | `{}` | {} | {} | {} |\n",
            case.name, case.tool, outcome, case.elapsed_ms, notes,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::ToolAnnotations;
    use std::sync::Arc;

    fn sample_tool(name: &'static str, read_only_hint: Option<bool>) -> Tool {
        let mut tool = Tool::new(name, "test tool", Arc::new(JsonObject::new()));
        if let Some(hint) = read_only_hint {
            tool.annotations = Some(ToolAnnotations::new().read_only(hint));
        }
        tool
    }

    fn sample_case(name: &str, tool: &str) -> MatrixCase {
        MatrixCase {
            name: name.into(),
            tool: tool.into(),
            note: None,
            arguments: JsonObject::new(),
            timeout_secs: None,
            expect: CaseExpectation::default(),
        }
    }

    #[test]
    fn a_source_block_goes_back_into_the_payload() {
        let json = serde_json::to_string_pretty(&json!({
            "data": {
                "body": {"file": "src/lib.rs", "line_start": 1, "line_end": 2, "text_block": 1},
            },
            "steps": [{"body": {"file": "src/a.rs", "line_start": 4, "text_block": 2}}],
        }))
        .expect("json");
        let response = json!({
            "content": [
                {"type": "text", "text": json},
                {"type": "text", "text": "// src/lib.rs:1-2\nfn a() {}\n    b();"},
                {"type": "text", "text": "// src/a.rs:4-4\nlet x = \"y\";"},
            ],
            "isError": false,
        });
        let payload = extract_payload(&response).expect("payload");
        assert_eq!(
            payload.pointer("/data/body/text"),
            Some(&json!("fn a() {}\n    b();"))
        );
        assert_eq!(
            payload.pointer("/steps/0/body/text"),
            Some(&json!("let x = \"y\";"))
        );
        assert!(payload.pointer("/data/body/text_block").is_none());
        // A one-block compact response reads as before.
        let compact = json!({"content": [{"type": "text", "text": "{\"a\":[1,2]}"}]});
        assert_eq!(extract_payload(&compact), Some(json!({"a": [1, 2]})));
    }

    #[test]
    fn refuses_write_capable_cases_without_allow_mutations() {
        let edit_tools = vec![
            sample_tool("observe", None),
            sample_tool("act", None),
            sample_tool("recover_workspace", None),
            sample_tool("custom_writer", Some(false)),
        ];
        for tool_name in ["act", "act_edit", "recover_workspace", "custom_writer"] {
            let err = enforce_read_only_policy(
                false,
                &edit_tools,
                &[sample_case("write-case", tool_name)],
            )
            .expect_err("write-capable case must be refused without --allow-mutations");
            let msg = format!("{err:#}");
            assert!(msg.contains("--allow-mutations"), "{tool_name}: {msg}");
            assert!(msg.contains(tool_name), "{tool_name}: {msg}");
        }
        let advertised =
            enforce_read_only_policy(false, &edit_tools, &[sample_case("read-case", "observe")])
                .expect("read-only case allowed");
        assert_eq!(
            advertised,
            vec!["act", "custom_writer", "recover_workspace"]
        );

        let allowed =
            enforce_read_only_policy(true, &edit_tools, &[sample_case("write-case", "act")])
                .expect("--allow-mutations permits write cases");
        assert_eq!(allowed, vec!["act", "custom_writer", "recover_workspace"]);
    }

    fn goldens(cases: Value) -> GoldenSet {
        let mut set = GoldenSet::new();
        golden::merge_golden_text(
            &mut set,
            json!({ "version": 1, "cases": cases })
                .to_string()
                .as_bytes(),
        )
        .expect("valid golden");
        set
    }

    fn tool_record(payload: Value) -> Value {
        json!({ "content": [{ "type": "text", "text": payload.to_string() }], "isError": false })
    }

    #[test]
    fn saved_records_read_back_as_what_the_call_produced() {
        assert_eq!(
            observed_from_saved(&json!({ "timeout": true })),
            Observed::Transport("tool call timed out (saved run)".into())
        );
        assert!(matches!(
            observed_from_saved(&json!({ "transport_failure": "pipe closed" })),
            Observed::Transport(text) if text.contains("pipe closed")
        ));
        assert_eq!(
            observed_from_saved(&json!({ "rpc_error": { "code": -32602, "message": "bad" } })),
            Observed::Rpc {
                code: -32602,
                message: "bad".into(),
                data: None
            }
        );
        let record = tool_record(json!({ "status": "ok" }));
        assert_eq!(
            observed_from_saved(&record),
            Observed::Tool {
                tool_error: false,
                response: record.clone()
            }
        );
    }

    #[test]
    fn grade_case_runs_expect_then_golden_checks() {
        let set = goldens(json!({
            "ok": { "checks": [{ "at": "/data/rows", "len": 2 }] },
            "known": { "known_defect": ["12 I-1"], "checks": [
                { "at": "/data/rows", "has_row": { "name": "z" }, "defect": "12 I-1" }] },
            "rpc": { "checks": [{ "at": "/code", "equals": -32602 }] },
            "anchor": { "known_defect": ["04 I-1"], "expect_defect": "04 I-1", "checks": [
                { "at": "/data/rows", "min_len": 1, "defect": "04 I-1" }] }
        }));
        let tool = Observed::Tool {
            tool_error: false,
            response: tool_record(
                json!({ "status": "ok", "data": { "rows": [{ "name": "a" }, { "name": "b" }] } }),
            ),
        };
        let mut case = sample_case("ok", "discover");
        case.expect.tool_error = Some(false);
        let ok = grade_case(&case, set.get("ok"), &tool, 1);
        assert_eq!(
            (ok.outcome, ok.pass, ok.golden_checks),
            (Outcome::Pass, true, 1)
        );
        assert_eq!(ok.status.as_deref(), Some("ok"));

        let known = grade_case(
            &sample_case("known", "discover"),
            set.get("known"),
            &tool,
            1,
        );
        assert_eq!((known.outcome, known.pass), (Outcome::KnownFail, false));
        assert_eq!(known.known_defect, vec!["12 I-1"]);

        let rejection = Observed::Rpc {
            code: -32602,
            message: "unknown kind".into(),
            data: None,
        };
        let mut negative = sample_case("rpc", "discover");
        negative.expect.rpc_error_codes = vec![-32602];
        let rpc = grade_case(&negative, set.get("rpc"), &rejection, 1);
        assert_eq!(
            (rpc.outcome, rpc.rpc_error_code),
            (Outcome::Pass, Some(-32602))
        );

        // The case expects a result; the defect makes it an RPC error today.
        let mut positive = sample_case("anchor", "discover");
        positive.expect.tool_error = Some(false);
        let anchor = grade_case(&positive, set.get("anchor"), &rejection, 1);
        assert_eq!(anchor.outcome, Outcome::KnownFail);
        assert!(anchor.failures.is_empty());

        let lost = grade_case(
            &case,
            set.get("ok"),
            &Observed::Transport("tool call timed out after 1s".into()),
            1,
        );
        assert_eq!(
            (lost.outcome, lost.transport_ok, lost.golden_checks),
            (Outcome::Fail, false, 0)
        );
    }

    #[test]
    fn counts_separate_the_four_outcomes_and_fail_only_on_two() {
        let set = goldens(json!({
            "a": { "checks": [{ "at": "/x", "present": false }] },
            "b": { "golden": "unknown", "reason": "not established" },
            "orphan": { "checks": [{ "at": "/x", "present": false }] }
        }));
        let result = |name: &str, outcome: Outcome, golden: GoldenState| CaseResult {
            name: name.into(),
            tool: "discover".into(),
            note: None,
            pass: outcome == Outcome::Pass,
            outcome,
            elapsed_ms: 0,
            transport_ok: true,
            tool_error: None,
            rpc_error_code: None,
            status: None,
            failures: Vec::new(),
            known_defect: Vec::new(),
            known_failures: Vec::new(),
            defects_now_passing: Vec::new(),
            golden,
            golden_checks: 0,
        };
        let cases = vec![
            result("a", Outcome::Pass, GoldenState::Checked),
            result("b", Outcome::KnownFail, GoldenState::Unknown),
            result("c", Outcome::Fail, GoldenState::None),
            result("d", Outcome::UnexpectedPass, GoldenState::None),
        ];
        let counts = CaseCounts::of(&cases, Some(&set));
        assert_eq!(
            counts,
            CaseCounts {
                passed: 1,
                failed: 1,
                known_failing: 1,
                unexpected_pass: 1,
                golden_checked: 1,
                golden_unknown: 1,
                golden_missing: 2,
                golden_unmatched: 1,
            }
        );
        assert!(counts.run_fails());
        let quiet = CaseCounts::of(&cases[..2], None);
        assert_eq!((quiet.golden_missing, quiet.golden_unmatched), (0, 0));
        assert!(
            !quiet.run_fails(),
            "a known failure alone does not fail the run"
        );
        let line = counts.console_line(4, true);
        assert!(line.contains("known_failing=1 unexpected_pass=1"), "{line}");
        assert!(line.contains("golden_unknown=1"), "{line}");
    }

    #[test]
    fn a_golden_expect_replaces_the_case_expect() {
        // The case file expects a result; the right answer is a rejection (for example an
        // unknown `profile` that must be refused).
        let set = goldens(json!({
            "bogus": {
                "known_defect": ["01 I-2"],
                "expect": { "rpc_error_codes": [-32602] },
                "expect_defect": "01 I-2",
                "checks": [{ "at": "/code", "equals": -32602, "defect": "01 I-2" }]
            }
        }));
        check_golden_expects(&set).expect("a valid golden expect");
        let mut case = sample_case("bogus", "discover");
        case.expect.tool_error = Some(false);

        let today = Observed::Tool {
            tool_error: false,
            response: tool_record(json!({ "status": "ok", "data": {} })),
        };
        let now = grade_case(&case, set.get("bogus"), &today, 1);
        assert_eq!(now.outcome, Outcome::KnownFail);
        assert!(now.failures.is_empty(), "{:?}", now.failures);
        assert!(
            now.known_failures[0].contains("expected an RPC error"),
            "{:?}",
            now.known_failures
        );

        let fixed = Observed::Rpc {
            code: -32602,
            message: "unknown profile `bogus`".into(),
            data: None,
        };
        let later = grade_case(&case, set.get("bogus"), &fixed, 1);
        assert_eq!(later.outcome, Outcome::UnexpectedPass);
        assert_eq!(later.defects_now_passing, vec!["01 I-2"]);

        let bad = goldens(json!({
            "c": { "expect": { "rpc_codes": [1] }, "checks": [{ "at": "/x", "present": false }] }
        }));
        let error = check_golden_expects(&bad).expect_err("an unknown expect field is refused");
        assert!(
            format!("{error:#}").contains("invalid `expect`"),
            "{error:#}"
        );
    }
}
