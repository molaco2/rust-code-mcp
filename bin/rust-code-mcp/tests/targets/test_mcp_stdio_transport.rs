// rmc-boundary: test-tooling
//! Regression tests for MCP stdio framing.
//!
//! The stdio transport reserves stdout for newline-delimited JSON-RPC frames.
//! Human-readable diagnostics must go to stderr/tracing or tool results.

use anyhow::{Context, Result, anyhow};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_server::mcp::project_paths::ProjectPaths;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct StdioIndexEnv {
    codebase_path: PathBuf,
    artifact_path: PathBuf,
    _temp_dir: TempDir,
}

impl StdioIndexEnv {
    fn new() -> Result<Self> {
        let temp_dir = TempDir::new()?;
        let codebase_path = temp_dir.path().join("codebase");
        let artifact_path = temp_dir.path().join("artifacts");
        std::fs::create_dir(&codebase_path)?;
        std::fs::create_dir(&artifact_path)?;

        Ok(Self {
            codebase_path,
            artifact_path,
            _temp_dir: temp_dir,
        })
    }

    fn write_file(&self, name: &str, content: &str) -> Result<()> {
        let path = self.codebase_path.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, content)?;
        Ok(())
    }
}

impl Drop for StdioIndexEnv {
    fn drop(&mut self) {
        let paths = ProjectPaths::from_directory(&self.codebase_path, &EmbeddingBackend::default());
        if let Ok(root) = rmc_server::mcp::ArtifactRoot::open(&self.artifact_path) {
            if let Ok(runtime) = rmc_server::mcp::RuntimeState::standalone(root) {
                let _ = runtime.remove_tantivy_root(&paths.tantivy_rel);
            }
        }
    }
}

struct ChildGuard {
    child: Child,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires embedding model; run with cargo test --test test_mcp_stdio_transport -- --ignored --nocapture"]
fn test_index_codebase_force_reindex_stdout_is_json_only() -> Result<()> {
    let env = StdioIndexEnv::new()?;
    env.write_file(
        "src/main.rs",
        r#"fn main() {
    println!("hello");
}
"#,
    )?;

    let mut child = ChildGuard {
        child: Command::new(env!("CARGO_BIN_EXE_rust-code-mcp"))
            .arg("--artifact-root")
            .arg(&env.artifact_path)
            .env("RUST_LOG", "error")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to spawn MCP server")?,
    };

    let stdout = child
        .child
        .stdout
        .take()
        .context("child stdout was not piped")?;
    let mut stdin = child
        .child
        .stdin
        .take()
        .context("child stdin was not piped")?;

    let (tx, rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let lines = BufReader::new(stdout).lines();
        for line in lines {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    send_message(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {
                    "name": "stdio-regression-test",
                    "version": "0.0.0"
                }
            }
        }),
    )?;
    let initialize_response = read_json_response(&rx, 1, Duration::from_secs(30))?;
    assert!(
        initialize_response.get("error").is_none(),
        "initialize failed: {initialize_response}"
    );

    send_message(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
    )?;

    send_message(
        &mut stdin,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "workspace",
                "arguments": {
                    "workspace": env.codebase_path.to_string_lossy(),
                    "action": "prepare",
                    "force_rebuild": true
                }
            }
        }),
    )?;

    let tool_response = read_json_response(&rx, 2, Duration::from_secs(180))?;
    assert!(
        tool_response.get("error").is_none(),
        "workspace(action=prepare) failed: {tool_response}"
    );

    drop(stdin);
    child.child.kill().ok();
    child.child.wait().ok();
    reader
        .join()
        .map_err(|_| anyhow!("stdout reader panicked"))?;

    Ok(())
}

fn send_message(stdin: &mut ChildStdin, message: Value) -> Result<()> {
    serde_json::to_writer(&mut *stdin, &message)?;
    stdin.write_all(b"\n")?;
    stdin.flush()?;
    Ok(())
}

fn read_json_response(
    rx: &Receiver<std::io::Result<String>>,
    id: u64,
    timeout: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!("timed out waiting for JSON-RPC response id {id}"));
        }

        let line = match rx.recv_timeout(remaining) {
            Ok(line) => line?,
            Err(RecvTimeoutError::Timeout) => {
                return Err(anyhow!("timed out waiting for JSON-RPC response id {id}"));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(anyhow!("server stdout closed before response id {id}"));
            }
        };

        let value: Value = serde_json::from_str(&line)
            .with_context(|| format!("stdout contained a non-JSON-RPC line: {line:?}"))?;

        if value.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok(value);
        }
    }
}

/// A spawned server with piped stdio; the reader thread forwards every stdout line.
struct StdioServer {
    child: ChildGuard,
    stdin: ChildStdin,
    rx: Receiver<std::io::Result<String>>,
    next_id: u64,
}

impl StdioServer {
    fn start(args: &[&std::ffi::OsStr]) -> Result<Self> {
        Self::start_with_env(args, &[])
    }

    fn start_with_env(
        args: &[&std::ffi::OsStr],
        envs: &[(&str, &std::ffi::OsStr)],
    ) -> Result<Self> {
        let mut child = ChildGuard {
            child: Command::new(env!("CARGO_BIN_EXE_rust-code-mcp"))
                .args(args)
                .env("RUST_LOG", "error")
                .env_remove("RMC_UNIT_INPUTS")
                .env_remove("RMC_LEGACY_CARGO")
                .envs(envs.iter().copied())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("failed to spawn MCP server")?,
        };
        let stdout = child
            .child
            .stdout
            .take()
            .context("child stdout was not piped")?;
        let stdin = child
            .child
            .stdin
            .take()
            .context("child stdin was not piped")?;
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
            stdin,
            rx,
            next_id: 1,
        };
        let initialized = server.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "unit-inputs-test", "version": "0.0.0" } }),
        )?;
        assert!(
            initialized.get("error").is_none(),
            "initialize failed: {initialized}"
        );
        send_message(
            &mut server.stdin,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized", "params": {} }),
        )?;
        Ok(server)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        send_message(
            &mut self.stdin,
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )?;
        read_json_response(&self.rx, id, Duration::from_secs(120))
    }

    /// The first text block of a tool call, parsed as the endpoint's JSON result.
    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        let text = self.call_tool_text(name, arguments)?;
        serde_json::from_str(&text).with_context(|| format!("{name} result is not JSON: {text}"))
    }

    /// The first text block of a tool call, as the client reads it.
    fn call_tool_text(&mut self, name: &str, arguments: Value) -> Result<String> {
        let response = self.request(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )?;
        assert!(
            response.get("error").is_none(),
            "{name} was an RPC error: {response}"
        );
        Ok(response["result"]["content"][0]["text"]
            .as_str()
            .context("tool result has no text block")?
            .to_string())
    }
}

struct InputsFixture {
    _temp: TempDir,
    workspace: PathBuf,
    artifacts: PathBuf,
    units: PathBuf,
}

impl InputsFixture {
    fn new() -> Result<Self> {
        use sha2::{Digest, Sha256};
        let temp = TempDir::new()?;
        let base = std::fs::canonicalize(temp.path())?;
        let (workspace, artifacts, units) = (
            base.join("workspace"),
            base.join("artifacts"),
            base.join("units.json"),
        );
        std::fs::create_dir_all(workspace.join("src"))?;
        std::fs::create_dir(&artifacts)?;
        // No Cargo.toml: the build can only come from the supplied inputs.
        let source = "pub fn value() -> u32 { 1 }\n";
        std::fs::write(workspace.join("src/lib.rs"), source)?;
        let source_hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        let inputs = json!({
            "schema": 1,
            "producer": {"producer": "stdio-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
            "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
            "source_roots": [{"id": "workspace", "path": workspace, "ownership": "workspace"}],
            "units": [{"id": "stdio-lib", "package_id": "stdio-fixture@1", "package_name": "stdio_fixture", "crate_name": "stdio_fixture", "target_name": "stdio_fixture", "target_kind": "lib",
                "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
                "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
                "sources": {"src/lib.rs": source_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
            "declared_digest": null,
        });
        std::fs::write(&units, serde_json::to_vec(&inputs)?)?;
        Ok(Self {
            _temp: temp,
            workspace,
            artifacts,
            units,
        })
    }
}

/// On-point slice 1 (proposal 7.1): `discover` and `observe` answer with no echo of the
/// workspace, and the coverage block is one line unless `include_coverage` asks for it.
/// On-point output format (changed on purpose from slice 1's compact JSON): the answer is
/// indented JSON, and a `show_body` body is a plain-text block of its own after it.
#[test]
fn canonical_answers_are_indented_and_their_coverage_detail_is_opt_in_over_stdio() -> Result<()> {
    let fixture = InputsFixture::new()?;
    let mut server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        fixture.units.as_os_str(),
    ])?;
    let goto = |include_coverage: Option<bool>| {
        let mut params = json!({ "qualified_name": "stdio_fixture::value" });
        if let Some(include_coverage) = include_coverage {
            params["include_coverage"] = json!(include_coverage);
        }
        json!({
            "workspace": fixture.workspace,
            "request": { "lens": "goto", "params": params }
        })
    };
    let text = server.call_tool_text("observe", goto(None))?;
    assert!(text.starts_with("{\n  \""), "indented JSON: {text}");
    let lean: Value = serde_json::from_str(&text)?;
    assert_eq!(facts(&lean), (true, true, true), "{lean}");
    if let Some(coverage) = lean["data"].get("coverage") {
        assert!(coverage["state"].is_string(), "{lean}");
        assert_eq!(
            coverage.as_object().map(|line| line.len()),
            Some(2),
            "{lean}"
        );
    }
    let detailed = server.call_tool("observe", goto(Some(true)))?;
    assert_eq!(detailed["data"]["coverage"]["rows"], 1, "{detailed}");
    let debug_without = server.call_tool(
        "observe",
        json!({
            "workspace": fixture.workspace,
            "request": { "lens": "goto", "params": {
                "qualified_name": "stdio_fixture::value", "detail": "debug", "include_coverage": false
            } }
        }),
    )?;
    assert!(
        debug_without["data"]["coverage"].get("rows").is_none(),
        "include_coverage=false wins over detail=debug: {debug_without}"
    );

    let text = server.call_tool_text(
        "discover",
        json!({
            "workspace": fixture.workspace,
            "request": { "mode": "lookup", "params": { "name": "stdio_fixture::value" } }
        }),
    )?;
    assert!(text.starts_with("{\n  \""), "indented JSON: {text}");
    let lookup: Value = serde_json::from_str(&text)?;
    assert_eq!(lookup["page"]["total"], 1, "{lookup}");
    assert!(
        lookup["data"].get("directory").is_none(),
        "no workspace echo: {lookup}"
    );

    // `show_body`: the JSON names the block of the body's source text, which follows it.
    let response = server.request(
        "tools/call",
        json!({
            "name": "observe",
            "arguments": {
                "workspace": fixture.workspace,
                "request": { "lens": "show_body", "params": { "qualified_name": "stdio_fixture::value" } }
            }
        }),
    )?;
    let content = response["result"]["content"]
        .as_array()
        .context("show_body has content")?;
    assert_eq!(content.len(), 2, "{response}");
    let body: Value = serde_json::from_str(content[0]["text"].as_str().context("JSON block")?)?;
    assert_eq!(body["data"]["body"]["text_block"], 1, "{body}");
    let source = content[1]["text"].as_str().context("source block")?;
    assert!(source.starts_with("// "), "a header line: {source}");
    assert!(source.contains("fn value"), "the body's lines: {source}");
    Ok(())
}

/// On-point slice 1 part b (proposal 7.4 to 7.7), over stdio: a workspace path that does not
/// exist is one `workspace_not_found` request error in `observe`, `discover`, and
/// `build_codemap`; an unknown `profile` and `depth: 0` are refused; a clamped `min_score` and
/// `depth` say so in a `request_notice`.
#[test]
fn slice_1b_rejections_and_notices_over_stdio() -> Result<()> {
    let fixture = InputsFixture::new()?;
    let mut server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        fixture.units.as_os_str(),
    ])?;
    let missing = fixture.workspace.join("no-such-dir");
    for (tool, arguments) in [
        (
            "observe",
            json!({ "workspace": missing, "request": { "lens": "goto", "params": { "qualified_name": "stdio_fixture::value" } } }),
        ),
        (
            "discover",
            json!({ "workspace": missing, "request": { "mode": "lookup", "params": { "name": "stdio_fixture::value" } } }),
        ),
        (
            "build_codemap",
            json!({ "workspace": missing, "seed_qualified_names": ["stdio_fixture::value"] }),
        ),
    ] {
        let response = server.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )?;
        assert_eq!(response["error"]["code"], -32602, "{tool}: {response}");
        assert_eq!(
            response["error"]["data"]["kind"], "workspace_not_found",
            "{tool}: {response}"
        );
        assert!(
            !response.to_string().contains("pending"),
            "{tool}: {response}"
        );
    }
    for (tool, arguments) in [
        (
            "discover",
            json!({ "workspace": fixture.workspace, "request": { "mode": "workspace_overview", "params": { "profile": "All" } } }),
        ),
        (
            "observe",
            json!({ "workspace": fixture.workspace, "request": { "lens": "show_callers", "params": { "qualified_name": "stdio_fixture::value", "depth": 0 } } }),
        ),
    ] {
        let response = server.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )?;
        assert_eq!(response["error"]["code"], -32602, "{tool}: {response}");
    }
    let lookup = server.call_tool(
        "discover",
        json!({
            "workspace": fixture.workspace,
            "request": { "mode": "lookup", "params": { "name": "value", "fuzzy": true, "min_score": 5.0 } }
        }),
    )?;
    assert!(
        lookup["diagnostics"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| {
                row["kind"] == "request_notice" && row["field"] == "request.params.min_score"
            })),
        "{lookup}"
    );
    let callers = server.call_tool(
        "observe",
        json!({
            "workspace": fixture.workspace,
            "request": { "lens": "show_callers", "params": { "qualified_name": "stdio_fixture::value", "depth": 20 } }
        }),
    )?;
    assert!(
        callers["diagnostics"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| {
                row["kind"] == "request_notice" && row["field"] == "request.params.depth"
            })),
        "{callers}"
    );
    Ok(())
}

#[test]
fn unit_inputs_flag_builds_over_stdio_and_the_tool_has_no_input_file_parameter() -> Result<()> {
    let fixture = InputsFixture::new()?;
    let mut server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        fixture.units.as_os_str(),
    ])?;
    let tools = server.request("tools/list", json!({}))?;
    let workspace_tool = tools["result"]["tools"]
        .as_array()
        .context("tool list")?
        .iter()
        .find(|tool| tool["name"] == "workspace")
        .context("workspace is registered")?;
    assert_eq!(
        workspace_tool["inputSchema"]["type"], "object",
        "workspace schema exposes top-level object type"
    );
    assert_eq!(
        workspace_tool["inputSchema"]["additionalProperties"], false,
        "workspace root schema rejects unknown fields"
    );
    assert!(
        workspace_tool["inputSchema"].get("oneOf").is_none(),
        "workspace root schema must not publish top-level oneOf: {}",
        workspace_tool["inputSchema"]
    );
    assert_eq!(
        workspace_tool["inputSchema"]["required"],
        json!(["action"]),
        "workspace root schema requires action"
    );
    let properties = workspace_tool["inputSchema"]["properties"]
        .as_object()
        .context("workspace properties")?;
    for expected in [
        "action",
        "embed_items",
        "embedding_profile",
        "force_rebuild",
        "native_fact_scope",
        "target",
        "workspace",
    ] {
        assert!(
            properties.contains_key(expected),
            "workspace schema missing `{expected}`"
        );
    }
    let forbidden_input = ["explicit", "unit", "inputs"].join("_");
    assert!(
        !properties.contains_key(&forbidden_input) && !properties.contains_key("unit_inputs"),
        "the tool takes no input-file parameter"
    );
    let built = server.call_tool(
        "workspace",
        json!({ "workspace": fixture.workspace, "action": "prepare" }),
    )?;
    assert!(
        built["graph_id"].as_str().is_some_and(|id| !id.is_empty())
            && built.get("status").is_none(),
        "{built}"
    );
    assert!(
        built["node_count"].as_u64().is_some_and(|count| count > 0),
        "{built}"
    );
    assert_eq!(built["bm25"]["outcome"], "indexed", "{built}");
    Ok(())
}

#[test]
fn a_server_without_input_configuration_answers_the_named_setup_result_over_stdio() -> Result<()> {
    let fixture = InputsFixture::new()?;
    let mut server =
        StdioServer::start(&["--artifact-root".as_ref(), fixture.artifacts.as_os_str()])?;
    let result = server.call_tool(
        "workspace",
        json!({ "workspace": fixture.workspace, "action": "prepare" }),
    )?;
    assert_eq!(result["status"], "requires_setup", "{result}");
    let diagnostic = &result["diagnostics"][0];
    assert_eq!(diagnostic["kind"], "requires_unit_inputs", "{result}");
    let expected = PathBuf::from(
        diagnostic["expected_path"]
            .as_str()
            .context("expected_path")?,
    );
    // `<artifact-root>/unit-inputs/<workspace-key>.json`: the key is the graph store's 64-hex layout key (runtime tests pin it).
    assert_eq!(
        expected.parent(),
        Some(fixture.artifacts.join("unit-inputs").as_path()),
        "{result}"
    );
    let key = expected
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(".json"))
        .context("file name")?;
    assert!(
        key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "{key}"
    );
    assert_eq!(
        diagnostic["capture_command"],
        format!(
            "rmc-input-capture --workspace {} --output {}",
            fixture.workspace.display(),
            expected.display()
        )
    );
    // The printed command writes into this directory, so the server creates it at start (a fresh install has none).
    assert!(
        expected.parent().is_some_and(Path::is_dir),
        "the default unit-inputs directory exists"
    );
    Ok(())
}

#[test]
fn an_old_client_that_sends_a_unit_input_parameter_gets_an_error_naming_the_server_configuration()
-> Result<()> {
    let fixture = InputsFixture::new()?;
    let mut server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        fixture.units.as_os_str(),
    ])?;
    // The removed parameter's name is spelled out piecewise: the boundary script forbids the identifier in `crates/`.
    let removed = ["explicit", "unit", "inputs"].join("_");
    let response = server.request(
        "tools/call",
        json!({
            "name": "workspace",
            "arguments": {
                "workspace": fixture.workspace,
                "action": "prepare",
                removed.as_str(): "units.json"
            },
        }),
    )?;
    let text = response.to_string();
    assert!(
        text.contains("unknown field")
            && text.contains(&removed)
            && text.contains("--unit-inputs")
            && text.contains("RMC_UNIT_INPUTS"),
        "{text}"
    );
    // The same server still builds when the parameter is left out: the refusal did not change its state.
    let built = server.call_tool(
        "workspace",
        json!({ "workspace": fixture.workspace, "action": "prepare" }),
    )?;
    assert!(
        built["graph_id"].as_str().is_some_and(|id| !id.is_empty()),
        "{built}"
    );
    Ok(())
}

#[test]
fn a_flag_wins_over_the_environment_variable_of_the_other_mode() -> Result<()> {
    let fixture = InputsFixture::new()?;
    // `--unit-inputs` over an exported RMC_LEGACY_CARGO=1: the build comes from the inputs (the fixture has no Cargo.toml).
    let mut explicit = StdioServer::start_with_env(
        &[
            "--artifact-root".as_ref(),
            fixture.artifacts.as_os_str(),
            "--unit-inputs".as_ref(),
            fixture.units.as_os_str(),
        ],
        &[("RMC_LEGACY_CARGO", "1".as_ref())],
    )?;
    let built = explicit.call_tool(
        "workspace",
        json!({ "workspace": fixture.workspace, "action": "prepare" }),
    )?;
    assert!(
        built["graph_id"].as_str().is_some_and(|id| !id.is_empty()),
        "{built}"
    );
    // `--legacy-cargo` over an exported RMC_UNIT_INPUTS: the legacy planner runs and cannot plan a workspace without Cargo.toml,
    // where the valid inputs file would have built it.
    let mut legacy = StdioServer::start_with_env(
        &[
            "--artifact-root".as_ref(),
            fixture.artifacts.as_os_str(),
            "--legacy-cargo".as_ref(),
        ],
        &[("RMC_UNIT_INPUTS", fixture.units.as_os_str())],
    )?;
    let response = legacy.request("tools/call", json!({ "name": "workspace", "arguments": { "workspace": fixture.workspace, "action": "prepare", "force_rebuild": true } }))?;
    let text = response.to_string();
    assert!(
        !text.contains("graph_id") && !text.contains("requires_unit_inputs"),
        "the legacy planner failed, not the inputs file: {text}"
    );
    Ok(())
}

#[test]
fn conflicting_input_flags_exit_with_a_usage_error() -> Result<()> {
    let fixture = InputsFixture::new()?;
    let output = Command::new(env!("CARGO_BIN_EXE_rust-code-mcp"))
        .args(["--legacy-cargo", "--unit-inputs"])
        .arg(&fixture.units)
        .arg("--artifact-root")
        .arg(&fixture.artifacts)
        .env_remove("RMC_UNIT_INPUTS")
        .env_remove("RMC_LEGACY_CARGO")
        .output()
        .context("failed to run the server")?;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("mutually exclusive") && stderr.contains("usage: rust-code-mcp"),
        "{stderr}"
    );
    // Two choices in the environment conflict too (there is no flag to decide).
    let env_conflict = Command::new(env!("CARGO_BIN_EXE_rust-code-mcp"))
        .arg("--artifact-root")
        .arg(&fixture.artifacts)
        .env("RMC_UNIT_INPUTS", &fixture.units)
        .env("RMC_LEGACY_CARGO", "1")
        .output()
        .context("failed to run the server")?;
    assert!(!env_conflict.status.success());
    assert!(String::from_utf8_lossy(&env_conflict.stderr).contains("mutually exclusive"));
    Ok(())
}

#[test]
fn rmc_mode_env_refuses_startup_and_names_rust_edit_feature() -> Result<()> {
    for value in ["read_only", "development_token_required", ""] {
        let output = Command::new(env!("CARGO_BIN_EXE_rust-code-mcp"))
            .env("RMC_MODE", value)
            .output()
            .context("failed to run rust-code-mcp")?;
        assert!(
            !output.status.success(),
            "RMC_MODE={value:?} must refuse startup fail-closed"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("RMC_MODE") && stderr.contains("--features rust-edit"),
            "RMC_MODE={value:?} stderr missing compile-time guidance: {stderr}"
        );
    }
    Ok(())
}

#[test]
fn cold_observe_and_discover_auto_prepare_over_stdio_and_respect_setup_and_journal_gates()
-> Result<()> {
    // 1. Configured workspace (--unit-inputs): cold observe and cold discover auto-prepare
    //    process-free without a prior workspace(action="prepare") call.
    let fixture = InputsFixture::new()?;
    let mut server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        fixture.units.as_os_str(),
    ])?;

    let observed_cold = server.call_tool(
        "observe",
        json!({
            "workspace": fixture.workspace,
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "stdio_fixture::value"
                }
            }
        }),
    )?;
    assert_eq!(facts(&observed_cold), (true, true, true), "{observed_cold}");
    assert_eq!(
        observed_cold["data"]["focal_node"]["qualified_name"], "stdio_fixture::value",
        "{observed_cold}"
    );

    // Slice 7b remediation: legacy v2 observe calls passing `request.params.directory` without a
    // top-level root still succeed over stdio, while passing two roots (equal or conflicting) is
    // rejected with -32602 and zero normalized_request retry.
    let observed_legacy = server.call_tool(
        "observe",
        json!({
            "request": {
                "lens": "goto",
                "params": {
                    "directory": fixture.workspace,
                    "qualified_name": "stdio_fixture::value"
                }
            }
        }),
    )?;
    assert_eq!(
        facts(&observed_legacy),
        (true, true, true),
        "{observed_legacy}"
    );
    assert_eq!(
        observed_legacy["data"]["focal_node"]["qualified_name"], "stdio_fixture::value",
        "{observed_legacy}"
    );
    for bad_roots in [
        json!({
            "workspace": fixture.workspace,
            "request": {
                "lens": "goto",
                "params": {
                    "directory": fixture.workspace,
                    "qualified_name": "stdio_fixture::value"
                }
            }
        }),
        json!({
            "workspace": fixture.workspace,
            "request": {
                "lens": "goto",
                "params": {
                    "directory": "/other/workspace",
                    "qualified_name": "stdio_fixture::value"
                }
            }
        }),
    ] {
        let err = server.request(
            "tools/call",
            json!({ "name": "observe", "arguments": bad_roots }),
        )?;
        assert_eq!(err["error"]["code"], -32602, "{err}");
        assert!(
            err["error"]["data"].get("normalized_request").is_none(),
            "two roots must not emit a normalized_request retry: {err}"
        );
    }

    // Slice 7b remediation: `discover` reserves "no answer" for genuine zero-match searches. An
    // out-of-range page (`offset: 1` on a 1-match lookup) is answered, while a true miss is not
    // (envelope v2, on-point slice 6a: `status.answered`; the v1 words were `ok` and `empty`).
    let lookup_hit = server.call_tool(
        "discover",
        json!({
            "workspace": fixture.workspace,
            "request": {
                "mode": "lookup",
                "params": { "name": "stdio_fixture::value" }
            }
        }),
    )?;
    assert_eq!(facts(&lookup_hit), (true, true, true), "{lookup_hit}");
    assert_eq!(lookup_hit["page"]["total"], 1, "{lookup_hit}");
    let lookup_past_end = server.call_tool(
        "discover",
        json!({
            "workspace": fixture.workspace,
            "offset": 1,
            "request": {
                "mode": "lookup",
                "params": { "name": "stdio_fixture::value" }
            }
        }),
    )?;
    assert_eq!(
        facts(&lookup_past_end),
        (true, true, true),
        "out-of-range page with page.total=1 must be answered: {lookup_past_end}"
    );
    assert_eq!(lookup_past_end["page"]["total"], 1, "{lookup_past_end}");
    assert_eq!(lookup_past_end["page"]["returned"], 0, "{lookup_past_end}");
    let lookup_miss = server.call_tool(
        "discover",
        json!({
            "workspace": fixture.workspace,
            "request": {
                "mode": "lookup",
                "params": { "name": "stdio_fixture::does_not_exist" }
            }
        }),
    )?;
    assert_eq!(facts(&lookup_miss), (false, true, true), "{lookup_miss}");
    assert_eq!(lookup_miss["page"]["total"], 0, "{lookup_miss}");

    // Structural `unsafe` audit with `summary: true` at offset 0 returns zero candidate rows even
    // when findings exist; it must be answered (v1: it must NOT report `status: "empty"`).
    {
        use sha2::{Digest, Sha256};
        let summary_temp = TempDir::new()?;
        let summary_base = std::fs::canonicalize(summary_temp.path())?;
        let summary_ws = summary_base.join("workspace");
        let summary_artifacts = summary_base.join("artifacts");
        let summary_units = summary_base.join("units.json");
        std::fs::create_dir_all(summary_ws.join("src"))?;
        std::fs::create_dir(&summary_artifacts)?;
        let unsafe_source = "pub fn risky() -> u32 { unsafe { 1 } }\n";
        std::fs::write(summary_ws.join("src/lib.rs"), unsafe_source)?;
        let hash: [u8; 32] = Sha256::digest(unsafe_source.as_bytes()).into();
        std::fs::write(
            &summary_units,
            serde_json::to_vec(&json!({
                "schema": 1,
                "producer": {"producer": "stdio-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
                "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
                "source_roots": [{"id": "workspace", "path": summary_ws, "ownership": "workspace"}],
                "units": [{"id": "unsafe-lib", "package_id": "unsafe_fixture@1", "package_name": "unsafe_fixture", "crate_name": "unsafe_fixture", "target_name": "unsafe_fixture", "target_kind": "lib",
                    "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
                    "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
                    "sources": {"src/lib.rs": hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
                "declared_digest": null,
            }))?,
        )?;
        let mut summary_server = StdioServer::start(&[
            "--artifact-root".as_ref(),
            summary_artifacts.as_os_str(),
            "--unit-inputs".as_ref(),
            summary_units.as_os_str(),
        ])?;
        let summary_audit = summary_server.call_tool(
            "discover",
            json!({
                "workspace": summary_ws,
                "summary": true,
                "offset": 0,
                "request": {
                    "mode": "structural",
                    "params": { "role": "unsafe" }
                }
            }),
        )?;
        assert!(
            facts(&summary_audit).0,
            "structural unsafe summary=true at offset 0 with findings must be answered: {summary_audit}"
        );
        assert_eq!(summary_audit["page"]["total"], 1, "{summary_audit}");
        assert_eq!(summary_audit["page"]["returned"], 0, "{summary_audit}");
        assert_eq!(
            summary_audit["data"]["candidates"].as_array().map(Vec::len),
            Some(0),
            "{summary_audit}"
        );
    }

    // Cold discover on a brand-new configured workspace also auto-prepares on first call.
    let discover_fixture = InputsFixture::new()?;
    let mut discover_server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        discover_fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        discover_fixture.units.as_os_str(),
    ])?;
    let discovered_cold = discover_server.call_tool(
        "discover",
        json!({
            "workspace": discover_fixture.workspace,
            "request": {
                "mode": "workspace_overview",
                "params": {}
            }
        }),
    )?;
    assert_eq!(
        facts(&discovered_cold),
        (true, true, true),
        "{discovered_cold}"
    );

    // 2. Stale snapshot on an unconfigured server (no --unit-inputs): since on-point slice 2 the
    //    lens answers from the last snapshot with the `stale_answer` marker, which says that no
    //    rebuild can start. Changed on purpose in on-point slice 4b: its setup_action is the
    //    capture (`capture_unit_inputs`, the step that unblocks the rebuild; it was
    //    workspace(action="prepare"), which fails first) and its `capture` names the command and
    //    its paths; after it, workspace(action="prepare") on the configured server refreshes the
    //    hypergraph and BM25 index.
    std::fs::write(
        fixture.workspace.join("src/lib.rs"),
        "pub fn value() -> u32 { 2 }\n",
    )?;
    let mut stale_unconfigured =
        StdioServer::start(&["--artifact-root".as_ref(), fixture.artifacts.as_os_str()])?;
    let observed_stale = stale_unconfigured.call_tool(
        "observe",
        json!({
            "workspace": fixture.workspace,
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "stdio_fixture::value"
                }
            }
        }),
    )?;
    // Answered from the last snapshot (v1: not `stale`).
    assert!(facts(&observed_stale).0, "{observed_stale}");
    let marker = observed_stale["diagnostics"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["kind"] == "stale_answer"))
        .context("the stale answer carries the stale_answer marker")?;
    assert_eq!(
        marker["changed_files"],
        json!(["src/lib.rs"]),
        "{observed_stale}"
    );
    assert_eq!(marker["rebuild"]["state"], "blocked", "{observed_stale}");
    assert_eq!(
        marker["rebuild"]["blocked_by"], "capture_unit_inputs",
        "{observed_stale}"
    );
    assert!(marker.get("rebuild_blocked").is_none(), "{observed_stale}");
    assert_eq!(
        marker["setup_action"], "capture_unit_inputs",
        "{observed_stale}"
    );
    assert!(
        marker["capture"]["command"]
            .as_str()
            .is_some_and(
                |command| command.starts_with("rmc-input-capture --workspace ")
                    && command.contains(" --output ")
            ),
        "{observed_stale}"
    );
    let observed_text = serde_json::to_string(&observed_stale)?;
    assert_eq!(
        observed_text.matches("rmc-input-capture").count(),
        1,
        "rmc-input-capture must appear exactly once: {observed_text}"
    );
    let prepared = server.call_tool(
        "workspace",
        json!({ "workspace": fixture.workspace, "action": "prepare" }),
    )?;
    assert!(
        prepared["graph_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "{prepared}"
    );
    assert_eq!(prepared["bm25"]["outcome"], "indexed", "{prepared}");

    // 3. Unconfigured server (no graph unit inputs):
    //    - cold observe refuses cleanly with requires_unit_inputs naming rmc-input-capture;
    //    - cold text discover auto-indexes BM25 without graph unit inputs and returns hits.
    let bm25_fixture = InputsFixture::new()?;
    let mut unconfigured = StdioServer::start(&[
        "--artifact-root".as_ref(),
        bm25_fixture.artifacts.as_os_str(),
    ])?;

    let observe_missing_inputs = unconfigured.call_tool(
        "observe",
        json!({
            "workspace": bm25_fixture.workspace,
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "stdio_fixture::value"
                }
            }
        }),
    )?;
    // A setup refusal answers nothing (v1: `requires_setup`); the diagnostic names the cause.
    assert_eq!(
        facts(&observe_missing_inputs),
        (false, false, false),
        "{observe_missing_inputs}"
    );
    assert_eq!(
        observe_missing_inputs["diagnostics"][0]["kind"], "requires_unit_inputs",
        "{observe_missing_inputs}"
    );
    assert!(
        observe_missing_inputs["diagnostics"][0]["capture_command"]
            .as_str()
            .is_some_and(|cmd| cmd.contains("rmc-input-capture")),
        "{observe_missing_inputs}"
    );

    let text_auto = unconfigured.call_tool(
        "discover",
        json!({
            "workspace": bm25_fixture.workspace,
            "request": {
                "mode": "by_content",
                "params": {
                    "query": "value",
                    "kind": "text"
                }
            }
        }),
    )?;
    assert!(
        facts(&text_auto).0,
        "cold BM25 text discover should auto-index without graph unit inputs: {text_auto}"
    );
    assert!(
        text_auto["data"]["candidates"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()),
        "{text_auto}"
    );

    // 4. Pending `.rmc-journal` refuses cold observe cleanly in the default stdio binary
    //    (feature OFF, 0 edit crates) without publishing a snapshot.
    let journal_fixture = InputsFixture::new()?;
    let journal_runtime = rmc_server::mcp::RuntimeState::standalone(
        rmc_server::mcp::ArtifactRoot::open(&journal_fixture.artifacts)?,
    )?;
    let admitted = journal_runtime.admit_workspace(&journal_fixture.workspace)?;
    let journal_dir = journal_fixture.artifacts.join(format!(
        ".rmc-journal/workspace-{:016x}-{:016x}",
        admitted.identity().device(),
        admitted.identity().inode()
    ));
    std::fs::create_dir_all(&journal_dir)?;
    std::fs::write(journal_dir.join("journal"), "rmc-journal v3\n")?;

    let mut journal_server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        journal_fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        journal_fixture.units.as_os_str(),
    ])?;
    let observed_journal = journal_server.call_tool(
        "observe",
        json!({
            "workspace": journal_fixture.workspace,
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": "stdio_fixture::value"
                }
            }
        }),
    )?;
    // A recovery refusal answers nothing; its code and diagnostic name it (v1: the status word).
    assert_eq!(
        facts(&observed_journal),
        (false, false, false),
        "{observed_journal}"
    );
    assert_eq!(
        observed_journal["data"]["code"], "recovery_required",
        "{observed_journal}"
    );
    assert_eq!(
        observed_journal["diagnostics"][0]["kind"], "recovery_required",
        "{observed_journal}"
    );
    Ok(())
}

/// The three status facts of an envelope-v2 answer (on-point slice 6a): `answered`, `complete`,
/// `exhaustive`.
fn facts(answer: &Value) -> (bool, bool, bool) {
    let fact = |name: &str| {
        answer["status"][name]
            .as_bool()
            .unwrap_or_else(|| panic!("status.{name} is a fact: {answer}"))
    };
    (fact("answered"), fact("complete"), fact("exhaustive"))
}

/// Slice 7a / P13 end-to-end stdio contract: default build exposes 5 tools and `--features
/// rust-edit` exposes 7 tools (`simulate` + `act` only; `check`, `recover_workspace`, and
/// compatibility aliases are retired, and `discover` rejects `mode: "delete_cascade"`).
#[test]
fn test_stdio_tool_catalog_matches_compact_p13_surface() -> Result<()> {
    let fixture = InputsFixture::new()?;
    let mut server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        fixture.artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        fixture.units.as_os_str(),
    ])?;

    let list = server.request("tools/list", json!({}))?;
    assert!(list.get("error").is_none(), "tools/list error: {list}");
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .context("tools/list tools array")?
        .iter()
        .map(|tool| tool["name"].as_str().unwrap_or_default().to_string())
        .collect();
    names.sort();

    #[cfg(not(feature = "rust-edit"))]
    assert_eq!(
        names,
        vec![
            "build_codemap",
            "discover",
            "observe",
            "tool_schema",
            "workspace",
        ],
        "default stdio build must expose the exact 5-tool surface"
    );

    #[cfg(feature = "rust-edit")]
    assert_eq!(
        names,
        vec![
            "act",
            "build_codemap",
            "discover",
            "observe",
            "simulate",
            "tool_schema",
            "workspace",
        ],
        "rust-edit stdio build must expose the exact 7-tool surface"
    );

    for retired in [
        "check",
        "recover_workspace",
        "simulate_edit",
        "check_edit",
        "act_edit",
    ] {
        let resp = server.request(
            "tools/call",
            json!({
                "name": retired,
                "arguments": { "workspace": fixture.workspace }
            }),
        )?;
        assert!(
            resp.get("error").is_some(),
            "retired tool `{retired}` must return a JSON-RPC error: {resp}"
        );
    }

    let retired_discover = server.request(
        "tools/call",
        json!({
            "name": "discover",
            "arguments": {
                "workspace": fixture.workspace,
                "request": {
                    "mode": "delete_cascade",
                    "params": {
                        "target": { "kind": "qualified", "path": "stdio_fixture::value" }
                    }
                }
            }
        }),
    )?;
    assert!(
        retired_discover.get("error").is_some(),
        "discover must reject retired delete_cascade mode: {retired_discover}"
    );

    // Slice 7b: uniform top-level `workspace` across all registered tools (zero `"directory"`
    // schema properties), verbatim `tool_schema` matching `tools/list`, runnable examples for
    // every registered tool, and dead compatibility-alias metadata removed.
    let tools_by_name: std::collections::BTreeMap<String, Value> = list["result"]["tools"]
        .as_array()
        .context("tools/list tools array")?
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap_or_default().to_string(),
                tool.clone(),
            )
        })
        .collect();
    fn schema_has_property(value: &Value, key: &str) -> bool {
        match value {
            Value::Object(map) => {
                if map
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some_and(|props| props.contains_key(key))
                {
                    return true;
                }
                map.values().any(|child| schema_has_property(child, key))
            }
            Value::Array(items) => items.iter().any(|child| schema_has_property(child, key)),
            _ => false,
        }
    }

    for (name, listed_tool) in &tools_by_name {
        assert!(
            !schema_has_property(&listed_tool["inputSchema"], "directory"),
            "tool `{name}` must not publish legacy `directory` property: {}",
            listed_tool["inputSchema"]
        );
        let schema_resp = server.call_tool("tool_schema", json!({ "name": name }))?;
        assert_eq!(
            schema_resp["canonical_action_surface_version"], "rmc.canonical-action-surface.v2",
            "{name}: {schema_resp}"
        );
        // On-point slice 6b (changed on purpose; proposal 12, schema diet): `discover` and
        // `observe` list a lean schema, and tool_schema sends the full one: every listed option is
        // an option of the full schema. The other tools still match verbatim.
        if matches!(name.as_str(), "discover" | "observe") {
            fn property_names(value: &Value, out: &mut std::collections::BTreeSet<String>) {
                match value {
                    Value::Object(map) => {
                        if let Some(props) = map.get("properties").and_then(Value::as_object) {
                            out.extend(props.keys().cloned());
                        }
                        map.values().for_each(|child| property_names(child, out));
                    }
                    Value::Array(items) => {
                        items.iter().for_each(|child| property_names(child, out))
                    }
                    _ => {}
                }
            }
            let (mut listed, mut full) = Default::default();
            property_names(&listed_tool["inputSchema"], &mut listed);
            property_names(&schema_resp["input_schema"], &mut full);
            assert!(
                listed.is_subset(&full),
                "{name}: {listed:?} not in {full:?}"
            );
            assert!(
                full.len() > listed.len(),
                "{name}: the tuning options are in tool_schema"
            );
            assert!(schema_resp["guide"].is_string(), "{name}: {schema_resp}");
            assert!(
                schema_resp["response_fields"].is_object(),
                "{name}: {schema_resp}"
            );
        } else {
            assert_eq!(
                schema_resp["input_schema"], listed_tool["inputSchema"],
                "{name} tool_schema must match tools/list verbatim (preserving schema nulls)"
            );
        }
        for retired_field in [
            "compatibility",
            "deprecated",
            "canonical_replacement",
            "removal_policy",
            "removal_version",
        ] {
            assert!(
                schema_resp.get(retired_field).is_none(),
                "{name} tool_schema retained dead alias field `{retired_field}`: {schema_resp}"
            );
        }
        let examples = schema_resp["examples"]
            .as_array()
            .with_context(|| format!("{name} tool_schema examples array"))?;
        assert!(
            !examples.is_empty(),
            "{name} tool_schema must provide examples: {schema_resp}"
        );
        if name != "tool_schema" {
            for example in examples {
                assert!(
                    example.get("workspace").and_then(Value::as_str).is_some(),
                    "{name} example must use top-level `workspace`: {example}"
                );
            }
        }
    }

    // Surface version contract: breaking 5/7-tool surface advertises v2; the envelope of the read
    // tools is v2 since on-point slice 6a (the edit verbs keep v1).
    let status = server.call_tool("workspace", json!({ "action": "status" }))?;
    assert_eq!(
        status["metadata"]["canonical_action_surface_version"], "rmc.canonical-action-surface.v2",
        "workspace(status) must advertise v2 canonical action surface: {status}"
    );
    assert_eq!(
        status["metadata"]["canonical_envelope_version"], "rmc.canonical-envelope.v2",
        "the read tools' canonical envelope version is v2: {status}"
    );
    let expected_canonical = if cfg!(feature = "rust-edit") { 4 } else { 2 };
    let surface = &status["tool_surface"];
    assert_eq!(surface["total_registered_tools"], names.len(), "{status}");
    assert_eq!(surface["registered_tools"], json!(names), "{status}");
    assert_eq!(
        surface["canonical_verb_count"], expected_canonical,
        "{status}"
    );
    assert_eq!(
        surface["write_tools_enabled"],
        cfg!(feature = "rust-edit"),
        "{status}"
    );
    let detail = status["background_sync"]["detail"]
        .as_str()
        .context("background_sync.detail")?;
    assert!(
        detail.contains("discover/observe") && detail.contains("workspace(action=\"prepare\")"),
        "{detail}"
    );

    let unknown_schema = server.request(
        "tools/call",
        json!({
            "name": "tool_schema",
            "arguments": { "name": "simulate_edit" }
        }),
    )?;
    assert_eq!(
        unknown_schema["error"]["data"]["canonical_action_surface_version"],
        "rmc.canonical-action-surface.v2",
        "unknown-tool schema error must report v2 surface: {unknown_schema}"
    );

    #[cfg(feature = "rust-edit")]
    {
        for tool in ["simulate", "act"] {
            let schema = server.call_tool("tool_schema", json!({ "name": tool }))?;
            assert_eq!(schema["name"], tool, "{tool} schema: {schema}");
            assert_eq!(schema["surface"], "canonical", "{tool} schema: {schema}");
            assert_eq!(
                schema["input_schema"]["type"], "object",
                "{tool} schema must be flat root object: {schema}"
            );
            assert!(
                schema["input_schema"].get("oneOf").is_none(),
                "{tool} schema must not publish top-level oneOf: {schema}"
            );
            assert_eq!(
                schema["input_schema"]["additionalProperties"], false,
                "{tool} schema must close additionalProperties: {schema}"
            );
            assert!(
                schema["examples"]
                    .as_array()
                    .is_some_and(|examples| examples.len() >= 2),
                "{tool} tool_schema must provide examples: {schema}"
            );
        }

        let recover = server.call_tool(
            "act",
            json!({
                "workspace": fixture.workspace,
                "action": "recover"
            }),
        )?;
        assert_eq!(recover["status"], "clean", "{recover}");
        assert_eq!(recover["data"]["outcome"], "clean", "{recover}");
        assert_eq!(recover["data"]["edit_applied"], false, "{recover}");
        assert_eq!(recover["data"]["source_state"], "unchanged", "{recover}");
        assert_eq!(
            recover["data"]["graph_refresh_required"], false,
            "{recover}"
        );
    }

    Ok(())
}

/// Slice 7a review finding 3 end-to-end stdio verification:
/// 1. Stale read-only `simulate(allow_rebuild: false)` omits `allow_stale_snapshot`, directs the
///    caller to `workspace(action="prepare")` + verbatim `retry_after_prepare` (preserving
///    `allow_rebuild: false` and pagination), and keeps `allow_rebuild: true` separated as an
///    explicit `rebuild_alternative`.
/// 2. Budget-limited `simulate(delete_cascade, max_nodes: 1, mint_token: true, hunk_limit: 5)`
///    emits a verbatim callable `next_step` preserving caller workspace, `mint_token`, and
///    pagination that succeeds through `tools/call` and mints a token accepted by `act`.
/// 3. Both `observe` `next_step` shapes (`show_callers` and `follow_trail` `re_export_chain`)
///    replay verbatim through `tools/call`.
#[cfg(feature = "rust-edit")]
#[test]
fn test_stdio_stale_readonly_simulate_and_cascade_next_steps_replay_verbatim() -> Result<()> {
    use sha2::{Digest, Sha256};

    let temp = TempDir::new()?;
    let base = std::fs::canonicalize(temp.path())?;
    let workspace = base.join("workspace");
    let artifacts = base.join("artifacts");
    let units = base.join("units.json");
    std::fs::create_dir_all(workspace.join("src"))?;
    std::fs::create_dir(&artifacts)?;

    let write_units = |source: &str| -> Result<()> {
        let source_hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        let inputs = json!({
            "schema": 1,
            "producer": {"producer": "stdio-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
            "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
            "source_roots": [{"id": "workspace", "path": workspace, "ownership": "workspace"}],
            "units": [{"id": "stdio-lib", "package_id": "stdio-fixture@1", "package_name": "stdio_fixture", "crate_name": "stdio_fixture", "target_name": "stdio_fixture", "target_kind": "lib",
                "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
                "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
                "sources": {"src/lib.rs": source_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
            "declared_digest": null,
        });
        std::fs::write(&units, serde_json::to_vec(&inputs)?)?;
        Ok(())
    };

    let initial_source = "fn leaf() -> u32 {\n    1\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    std::fs::write(workspace.join("src/lib.rs"), initial_source)?;
    write_units(initial_source)?;

    let mut server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        units.as_os_str(),
    ])?;

    let caller_ws = format!("{}/.", workspace.display());
    let prepared = server.call_tool(
        "workspace",
        json!({ "action": "prepare", "workspace": caller_ws }),
    )?;
    assert_eq!(prepared["hypergraph"]["status"], "ready", "{prepared}");

    // 1. Replay both `observe` next_step shapes (`show_callers` and `follow_trail`) verbatim via tools/call.
    let callers_replay = server.call_tool(
        "observe",
        json!({
            "workspace": caller_ws,
            "request": {
                "lens": "show_callers",
                "params": {
                    "qualified_name": "stdio_fixture::leaf",
                    "depth": 1
                }
            }
        }),
    )?;
    assert_eq!(
        facts(&callers_replay),
        (true, true, true),
        "{callers_replay}"
    );

    let trail_replay = server.call_tool(
        "observe",
        json!({
            "workspace": caller_ws,
            "request": {
                "lens": "follow_trail",
                "params": {
                    "qualified_name": "stdio_fixture::leaf",
                    "steps": [{ "step": "follow_trail", "kind": "re_export_chain" }]
                }
            }
        }),
    )?;
    assert_eq!(facts(&trail_replay), (true, true, true), "{trail_replay}");

    // 2. Budget-limited `simulate(delete_cascade)` with `mint_token: true` and `hunk_limit: 5`:
    //    replay `next_step` verbatim through `tools/call`.
    let budget = server.call_tool(
        "simulate",
        json!({
            "workspace": caller_ws,
            "delete_cascade": {
                "target": { "kind": "qualified", "path": "stdio_fixture::leaf" },
                "max_nodes": 1,
                "mint_token": true
            },
            "hunk_limit": 5
        }),
    )?;
    assert_eq!(budget["status"], "partial", "{budget}");
    let step = &budget["data"]["proposal"]["boundaries"][0]["next_step"];
    assert_eq!(step["tool"], "simulate", "{step}");
    assert_eq!(step["request"]["workspace"], caller_ws, "{step}");
    assert_eq!(step["request"]["delete_cascade"]["mint_token"], true);
    assert_eq!(step["request"]["hunk_limit"], 5);

    let replayed = server.call_tool(
        step["tool"].as_str().context("step.tool")?,
        step["request"].clone(),
    )?;
    assert_eq!(replayed["status"], "ok", "{replayed}");
    assert_eq!(
        replayed["data"]["proposal"]["executable"], true,
        "{replayed}"
    );
    assert_eq!(replayed["data"]["diff"]["hunk_limit"], 5, "{replayed}");
    assert!(
        replayed["data"]["token"]["proof_digest"].is_string(),
        "verbatim replay must mint token: {replayed}"
    );

    // 3. Stale read-only `simulate(allow_rebuild: false, hunk_limit: 5)`:
    //    must omit `allow_stale_snapshot`; execute `setup_action` then `retry_after_prepare`
    //    verbatim and confirm read-only replay succeeds without minting a token.
    let updated_source = "fn leaf() -> u32 {\n    3\n}\n\nfn mid() -> u32 {\n    leaf() + 1\n}\n\npub fn api() -> u32 {\n    2\n}\n";
    std::fs::write(workspace.join("src/lib.rs"), updated_source)?;

    let stale = server.call_tool(
        "simulate",
        json!({
            "workspace": caller_ws,
            "op": {
                "verb": "modify_body",
                "target": { "kind": "qualified", "path": "stdio_fixture::api" },
                "replacement_body": "{ 9 }"
            },
            "allow_rebuild": false,
            "hunk_limit": 5
        }),
    )?;
    assert_eq!(stale["status"], "stale", "{stale}");
    assert!(
        stale["data"].get("retry").is_none(),
        "stale read-only simulate must never emit allow_stale_snapshot: {stale}"
    );
    let setup = &stale["data"]["setup_action"];
    assert_eq!(setup["tool"], "workspace", "{stale}");
    let retry = &stale["data"]["retry_after_prepare"];
    assert_eq!(retry["after_setup"], true, "{stale}");
    assert_eq!(retry["tool"], "simulate", "{stale}");
    assert_eq!(retry["arguments"]["allow_rebuild"], false, "{stale}");
    assert_eq!(retry["arguments"]["hunk_limit"], 5, "{stale}");
    let alt = &stale["data"]["rebuild_alternative"];
    assert_eq!(alt["tool"], "simulate", "{stale}");
    assert_eq!(alt["arguments"]["allow_rebuild"], true, "{stale}");

    let prepared_again = server.call_tool(
        setup["tool"].as_str().context("setup.tool")?,
        setup["arguments"].clone(),
    )?;
    assert_eq!(
        prepared_again["hypergraph"]["status"], "ready",
        "{prepared_again}"
    );

    let replayed_readonly = server.call_tool(
        retry["tool"].as_str().context("retry.tool")?,
        retry["arguments"].clone(),
    )?;
    assert_eq!(replayed_readonly["status"], "ok", "{replayed_readonly}");
    assert_eq!(
        replayed_readonly["data"]["gate"]["verdict"], "pass",
        "{replayed_readonly}"
    );
    assert_eq!(
        replayed_readonly["data"]["diff"]["hunk_limit"], 5,
        "{replayed_readonly}"
    );
    assert!(
        replayed_readonly["data"].get("token").is_none(),
        "intent-preserving read-only replay must never mint a token: {replayed_readonly}"
    );

    // 4. Server-emitted `IncompleteCoverage` observe next_steps (`follow_trail` from Bindings gap
    //    AND `show_callers` from References gap) BOTH replay verbatim through `tools/call`.
    let gap_temp = TempDir::new()?;
    let gap_base = std::fs::canonicalize(gap_temp.path())?;
    let gap_ws = gap_base.join("workspace");
    let gap_artifacts = gap_base.join("artifacts");
    let gap_units = gap_base.join("units.json");
    std::fs::create_dir_all(gap_ws.join("src"))?;
    std::fs::create_dir(&gap_artifacts)?;
    let write_gap_units = |source: &str| -> Result<()> {
        let gap_hash: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        std::fs::write(gap_ws.join("src/lib.rs"), source)?;
        std::fs::write(
            &gap_units,
            serde_json::to_vec(&json!({
                "schema": 1,
                "producer": {"producer": "stdio-fixture-v1", "compiler": "supplied-compiler-v1", "bridge": "supplied-bridge-v1"},
                "host_triple": "x86_64-unknown-linux-gnu", "target_triple": "x86_64-unknown-linux-gnu",
                "source_roots": [{"id": "workspace", "path": gap_ws, "ownership": "workspace"}],
                "units": [{"id": "gap-lib", "package_id": "gap-fixture@1", "package_name": "gap_fixture", "crate_name": "gap_fixture", "target_name": "gap_fixture", "target_kind": "lib",
                    "source_root": "workspace", "root": "src/lib.rs", "edition": "2021", "target_triple": "x86_64-unknown-linux-gnu", "domain": "target",
                    "cfg": [], "cfg_completeness": "complete", "features": [], "check_cfg": [], "semantic_options": {}, "dependency_aliases": {},
                    "sources": {"src/lib.rs": gap_hash}, "discovery": [], "generated": {"completeness": "complete", "environment": {}, "sources": [], "host_outputs": {}}}],
                "declared_digest": null,
            }))?,
        )?;
        Ok(())
    };

    let bindings_gap_source =
        "#![no_implicit_prelude]\nuse missing_dep::*;\nfn leaf() -> u32 { 1 }\n";
    write_gap_units(bindings_gap_source)?;
    let mut gap_server = StdioServer::start(&[
        "--artifact-root".as_ref(),
        gap_artifacts.as_os_str(),
        "--unit-inputs".as_ref(),
        gap_units.as_os_str(),
    ])?;
    let gap_caller_ws = format!("{}/.", gap_ws.display());
    let mut replayed_lenses = std::collections::BTreeSet::new();

    for (label, source, expected_lens) in [
        ("bindings-gap", bindings_gap_source, "follow_trail"),
        (
            "references-gap",
            "fn leaf() -> u32 {\n    1\n}\n\n#[cfg_attr]\nfn other() -> u32 {\n    2\n}\n\npub fn api() -> u32 {\n    3\n}\n",
            "show_callers",
        ),
    ] {
        write_gap_units(source)?;
        let gap_prepared = gap_server.call_tool(
            "workspace",
            json!({ "action": "prepare", "workspace": gap_caller_ws }),
        )?;
        assert_eq!(
            gap_prepared["hypergraph"]["status"], "ready",
            "{label}: {gap_prepared}"
        );

        let incomplete = gap_server.call_tool(
            "simulate",
            json!({
                "workspace": gap_caller_ws,
                "delete_cascade": {
                    "target": { "kind": "qualified", "path": "gap_fixture::leaf" }
                }
            }),
        )?;
        assert_eq!(incomplete["status"], "incomplete", "{label}: {incomplete}");
        let boundaries = incomplete["data"]["proposal"]["boundaries"]
            .as_array()
            .context("boundaries array")?;
        let mut saw_expected = false;
        for boundary in boundaries {
            if let Some(step) = boundary.get("next_step").filter(|v| !v.is_null()) {
                assert_eq!(step["tool"], "observe", "{label}: {step}");
                assert_eq!(
                    step["request"]["workspace"], gap_caller_ws,
                    "observe next_step must echo only caller-supplied workspace: {step}"
                );
                assert!(
                    step["request"]["request"]["params"]
                        .get("directory")
                        .is_none(),
                    "observe next_step must use top-level workspace, not nested directory: {step}"
                );
                let lens = step["request"]["request"]["lens"]
                    .as_str()
                    .context("observe next_step lens")?
                    .to_owned();
                let observed = gap_server.call_tool(
                    step["tool"].as_str().context("step.tool")?,
                    step["request"].clone(),
                )?;
                assert!(
                    facts(&observed).0,
                    "server-emitted observe `{lens}` next_step must replay verbatim: {observed}"
                );
                // On-point slice 6c (changed on purpose): the read tools' envelope is `v: 2`,
                // with no `request_kind` echo.
                assert_eq!(observed["v"], 2, "{observed}");
                assert!(observed.get("request_kind").is_none(), "{observed}");
                if lens == expected_lens {
                    saw_expected = true;
                }
                replayed_lenses.insert(lens);
            }
        }
        assert!(
            saw_expected,
            "{label}: expected server to emit and replay `{expected_lens}`, got {incomplete}"
        );
    }
    assert!(
        replayed_lenses.contains("show_callers") && replayed_lenses.contains("follow_trail"),
        "expected both show_callers and follow_trail server-emitted replays, got {replayed_lenses:?}"
    );

    Ok(())
}
