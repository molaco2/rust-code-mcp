//! Slice 3 — Standalone Canonical 40-Capability Behavior Witness Suite.
//!
//! Drives the **real public MCP boundary** (`rmcp` client <-> `SearchToolRouter`
//! over an in-process duplex pipe) against a shared two-crate Cargo workspace
//! (`core_lib` + `app_bin`, plus external path dependency `ext_dep`) with a live
//! native hypergraph snapshot, BM25 index, and deterministic local mock embeddings.
//!
//! All 40 legacy granular tools have been retired; this suite verifies that every
//! one of those 40 capabilities continues to work cleanly through the canonical
//! `observe` and `discover` verbs (plus standalone `build_codemap` and the live
//! `tools/list` inventory of 5 default / 7 `rust-edit` tools).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};
use tempfile::TempDir;

const PROFILE: &str = "openrouter-text-embedding-3-large";
const EMBED_DIM: usize = 3072;

// ---------------------------------------------------------------------------
// Deterministic local OpenRouter-compatible mock embeddings server
// ---------------------------------------------------------------------------

struct MockEmbeddingServer {
    base_url: String,
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockEmbeddingServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
        let addr = listener.local_addr().expect("mock server addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                handle_mock_http(&mut stream);
            }
        });

        Self {
            base_url: format!("http://{addr}/v1/embeddings"),
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for MockEmbeddingServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_mock_http(stream: &mut TcpStream) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut header_end = None;
    let mut content_length = 0usize;

    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none()
            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let end = pos + 4;
            header_end = Some(end);
            let headers = String::from_utf8_lossy(&raw[..end]);
            for line in headers.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
        }
        if let Some(end) = header_end
            && raw.len() >= end + content_length
        {
            break;
        }
    }

    let Some(end) = header_end else {
        return;
    };
    let body_bytes = &raw[end..end + content_length];
    let req: Value = serde_json::from_slice(body_bytes).unwrap_or_default();
    let inputs: Vec<String> = match req.get("input") {
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| v.as_str().unwrap_or_default().to_string())
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    };

    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(index, text)| {
            json!({
                "index": index,
                "embedding": deterministic_embedding(text),
            })
        })
        .collect();

    let resp_body = serde_json::to_string(&json!({
        "data": data,
        "usage": {
            "prompt_tokens": inputs.len() as u64 * 4,
            "total_tokens": inputs.len() as u64 * 4
        }
    }))
    .expect("serialize mock embedding response");

    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn deterministic_embedding(text: &str) -> Vec<f32> {
    let mut vec = vec![0.0f32; EMBED_DIM];
    let lower = text.to_ascii_lowercase();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in lower.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }

    if lower.contains("parse_header") || lower.contains("http_header") {
        // Cluster 1 (3 functions): very close to axis 0 (cosine > 0.99).
        vec[0] = 1.0;
        let slot = 10 + (hash as usize % 20);
        vec[slot] = 0.05;
    } else if lower.contains("matrix_math") || lower.contains("determinant") {
        // Cluster 2 (2 functions): very close to axis 1 (cosine > 0.99).
        vec[1] = 1.0;
        let slot = 40 + (hash as usize % 20);
        vec[slot] = 0.05;
    } else {
        // Everything else lands on its own near-orthogonal hash axis in [100..3072).
        let primary = 100 + (hash as usize % (EMBED_DIM - 100));
        let secondary = 100 + ((hash.rotate_left(17) as usize) % (EMBED_DIM - 100));
        vec[primary] = 1.0;
        vec[secondary] += 0.25;
    }

    let norm: f32 = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        for v in &mut vec {
            *v /= norm;
        }
    }
    vec
}

// ---------------------------------------------------------------------------
// RAII env var guard for mock embedding config
// ---------------------------------------------------------------------------

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set_all(vars: &[(&'static str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(vars.len());
        for &(key, val) in vars {
            saved.push((key, std::env::var(key).ok()));
            // SAFETY: Single-test target; no concurrent env readers outside this harness.
            unsafe { std::env::set_var(key, val) };
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, prev) in self.saved.drain(..).rev() {
            // SAFETY: Single-test target cleanup.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared two-crate Cargo workspace fixture covering all 40 capabilities
// ---------------------------------------------------------------------------

fn materialize_canonical_workspace(ws_root: &Path, ext_root: &Path) {
    let write_in = |base: &Path, rel: &str, body: &str| {
        let path = base.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, body).expect("write fixture file");
    };
    let write = |rel: &str, body: &str| write_in(ws_root, rel, body);

    write_in(
        ext_root,
        "Cargo.toml",
        r#"[package]
name = "ext_dep"
version = "0.1.0"
edition = "2021"
"#,
    );
    write_in(
        ext_root,
        "src/lib.rs",
        r#"//! External non-workspace path dependency for ExternalSymbol trail coverage.

/// External marker type imported and used by workspace code.
pub struct ExternalMarker;
"#,
    );

    write(
        "Cargo.toml",
        r#"[workspace]
members = ["core_lib", "app_bin"]
resolver = "2"
"#,
    );

    write(
        "core_lib/Cargo.toml",
        r#"[package]
name = "core_lib"
version = "0.1.0"
edition = "2021"
"#,
    );

    write(
        "core_lib/src/lib.rs",
        r#"//! Core library fixture for canonical 40-capability tests.

pub mod api;
pub mod audits;
pub mod calls;
pub mod edge_syms;
pub mod model;
pub mod sigs;
pub mod sim;

pub use crate::api::ExportedToken;

#[cfg(test)]
mod tests {
    #[allow(dead_code)]
    struct TestOnlyStruct {
        flag: bool,
    }

    #[test]
    fn test_only_fn() {
        let _ = crate::calls::leaf_target();
    }
}
"#,
    );

    write(
        "core_lib/src/model.rs",
        r#"//! Core data types.

/// Documented token.
pub struct SharedToken {
    /// Numeric payload.
    pub value: u32,
}

pub struct UndocNoDerive {
    pub id: u32,
}

#[allow(dead_code)]
struct PrivNoDerive {
    x: u32,
}

/// Lifecycle status enum.
pub enum Status {
    /// Ready to serve.
    Ready,
    /// Failed with code.
    Failed(u32),
    /// Waiting.
    Pending,
}

/// Type name that collides with `app_bin::CollidingName`.
pub struct CollidingName;

/// Unused public helper function for dead-pub tests.
pub fn unused_pub_fn() -> u32 {
    99
}

/// Value-namespace function used to trigger `pub_use_pub_type`.
#[allow(non_snake_case)]
pub fn DualName() {}
"#,
    );

    write(
        "core_lib/src/api.rs",
        r#"//! Public API re-exports and helpers.

use crate::model::Status;
pub use crate::model::DualName;
pub use crate::model::SharedToken as ExportedToken;

/// Type alias sharing name with explicit `pub use DualName` in the same module.
pub type DualName = u32;

/// Reads value from a `SharedToken`.
pub fn read_token(token: &ExportedToken) -> u32 {
    token.value
}

/// Converts a `SharedToken` to a `Status`.
pub fn token_status(token: &ExportedToken) -> Status {
    if token.value > 0 {
        Status::Ready
    } else {
        Status::Pending
    }
}

fn private_api_helper() -> u32 {
    1
}

/// Uses private helper internally.
pub fn public_api_entry() -> u32 {
    private_api_helper()
}
"#,
    );

    write(
        "core_lib/src/calls.rs",
        r#"//! Diamond and recursive call graphs.

/// Leaf target called directly and indirectly in a diamond.
pub fn leaf_target() -> u32 {
    42
}

/// First diamond branch calling `leaf_target`.
pub fn branch_a() -> u32 {
    leaf_target()
}

/// Shared caller calling both `leaf_target` directly and `branch_a`.
pub fn shared_mid() -> u32 {
    leaf_target() + branch_a()
}

/// Top-level transitive caller reaching `leaf_target` in 2 hops via `shared_mid`.
pub fn top_caller() -> u32 {
    shared_mid()
}

/// Mutual recursion A.
pub fn rec_a(n: u32) -> u32 {
    if n == 0 { 0 } else { rec_b(n - 1) }
}

/// Mutual recursion B.
pub fn rec_b(n: u32) -> u32 {
    if n == 0 { 0 } else { rec_a(n - 1) }
}

/// 6-function recursion cycle member 1 (exceeds default max_cycle_length=5).
pub fn cyc_1(n: u32) -> u32 {
    if n == 0 { 0 } else { cyc_2(n - 1) }
}

/// 6-function recursion cycle member 2.
pub fn cyc_2(n: u32) -> u32 {
    if n == 0 { 0 } else { cyc_3(n - 1) }
}

/// 6-function recursion cycle member 3.
pub fn cyc_3(n: u32) -> u32 {
    if n == 0 { 0 } else { cyc_4(n - 1) }
}

/// 6-function recursion cycle member 4.
pub fn cyc_4(n: u32) -> u32 {
    if n == 0 { 0 } else { cyc_5(n - 1) }
}

/// 6-function recursion cycle member 5.
pub fn cyc_5(n: u32) -> u32 {
    if n == 0 { 0 } else { cyc_6(n - 1) }
}

/// 6-function recursion cycle member 6.
pub fn cyc_6(n: u32) -> u32 {
    if n == 0 { 0 } else { cyc_1(n - 1) }
}

/// Constant read by `ref_helper` to verify `include_references` in call trees.
pub const CALL_LIMIT: u32 = 10;

/// Helper that reads non-callable constant `CALL_LIMIT`.
pub fn ref_helper() -> u32 {
    CALL_LIMIT
}

/// Entry function calling `ref_helper` (which reads `CALL_LIMIT`).
pub fn ref_entry() -> u32 {
    ref_helper()
}
"#,
    );

    let mut edge_syms_src = String::from(
        "//! Public constants imported across crates to exceed the 20-symbol edge cap.\n\n",
    );
    for idx in 1..=22 {
        edge_syms_src.push_str(&format!(
            "/// Cross-crate edge symbol {idx:02}.\npub const EDGE_SYM_{idx:02}: u32 = {idx};\n"
        ));
    }
    write("core_lib/src/edge_syms.rs", &edge_syms_src);

    write(
        "core_lib/src/audits.rs",
        r#"//! Deliberate audit findings for structural audit coverage.

/// Mutable global static.
pub static mut GLOBAL_COUNTER: u32 = 0;

/// Unsafe pointer read.
pub fn risky_read(ptr: *const u32) -> u32 {
    unsafe { *ptr }
}

/// Function body with `.unwrap()`.
pub fn unwrap_value(opt: Option<u32>) -> u32 {
    opt.unwrap()
}

/// Function creating both an unbounded and a bounded mpsc channel.
pub fn make_channels() {
    let _unbounded = std::sync::mpsc::channel::<u32>();
    let _bounded = std::sync::mpsc::sync_channel::<u32>(16);
}
"#,
    );

    write(
        "core_lib/src/sigs.rs",
        r#"//! Signatures and attributes for filter/module-scope coverage.

/// Async attributed computation.
#[inline]
#[must_use]
pub async fn async_compute(a: u32, b: &str) -> Result<u32, String> {
    Ok(a + b.len() as u32)
}

/// Sync attributed helper.
#[inline]
pub fn sync_helper(a: u32) -> u32 {
    a
}

/// Nested submodule for `scope.module` filtering tests.
pub mod inner {
    /// Inner attributed function with two u32 params.
    #[inline]
    pub fn inner_fn(x: u32, y: u32) -> u32 {
        x + y
    }
}
"#,
    );

    write(
        "core_lib/src/sim.rs",
        r#"//! Distinct semantic groups for search/similarity/cluster coverage.

/// Parses HTTP header buffer variant A (`parse_header`).
pub fn parse_header_a(http_header_buf: &[u8]) -> usize {
    http_header_buf.len() + 1
}

/// Parses HTTP header buffer variant B (`parse_header`).
pub fn parse_header_b(http_header_buf: &[u8]) -> usize {
    http_header_buf.len() + 2
}

/// Parses HTTP header buffer variant C (`parse_header`).
pub fn parse_header_c(http_header_buf: &[u8]) -> usize {
    http_header_buf.len() + 3
}

/// Computes matrix determinant alpha (`matrix_math`).
pub fn matrix_math_alpha(determinant_row: &[f64]) -> f64 {
    determinant_row.iter().sum::<f64>() + 1.0
}

/// Computes matrix determinant beta (`matrix_math`).
pub fn matrix_math_beta(determinant_row: &[f64]) -> f64 {
    determinant_row.iter().sum::<f64>() + 2.0
}
"#,
    );

    let app_cargo = format!(
        "[package]\nname = \"app_bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore_lib = {{ path = \"../core_lib\" }}\next_dep = {{ path = {:?} }}\n",
        ext_root.display().to_string()
    );
    write("app_bin/Cargo.toml", &app_cargo);

    write(
        "app_bin/src/lib.rs",
        r#"//! Consumer crate exercising cross-crate calls, edges, collisions, and forbidden rules.

use core_lib::api::{ExportedToken, read_token};
use core_lib::calls::leaf_target;
use core_lib::edge_syms::{
    EDGE_SYM_01, EDGE_SYM_02, EDGE_SYM_03, EDGE_SYM_04, EDGE_SYM_05, EDGE_SYM_06, EDGE_SYM_07,
    EDGE_SYM_08, EDGE_SYM_09, EDGE_SYM_10, EDGE_SYM_11, EDGE_SYM_12, EDGE_SYM_13, EDGE_SYM_14,
    EDGE_SYM_15, EDGE_SYM_16, EDGE_SYM_17, EDGE_SYM_18, EDGE_SYM_19, EDGE_SYM_20, EDGE_SYM_21,
    EDGE_SYM_22,
};
use ext_dep::ExternalMarker;

/// Collides with `core_lib::model::CollidingName`.
pub struct CollidingName;

/// Cross-crate caller into `core_lib` that also references `ext_dep::ExternalMarker`.
pub fn cross_crate_caller() -> u32 {
    let _marker = ExternalMarker;
    let token = ExportedToken {
        value: leaf_target(),
    };
    let edge_sum = EDGE_SYM_01
        + EDGE_SYM_02
        + EDGE_SYM_03
        + EDGE_SYM_04
        + EDGE_SYM_05
        + EDGE_SYM_06
        + EDGE_SYM_07
        + EDGE_SYM_08
        + EDGE_SYM_09
        + EDGE_SYM_10
        + EDGE_SYM_11
        + EDGE_SYM_12
        + EDGE_SYM_13
        + EDGE_SYM_14
        + EDGE_SYM_15
        + EDGE_SYM_16
        + EDGE_SYM_17
        + EDGE_SYM_18
        + EDGE_SYM_19
        + EDGE_SYM_20
        + EDGE_SYM_21
        + EDGE_SYM_22;
    read_token(&token) + edge_sum
}
"#,
    );
}

// ---------------------------------------------------------------------------
// In-process MCP client harness
// ---------------------------------------------------------------------------

struct CanonicalEnv {
    _workspace_dir: TempDir,
    _artifact_dir: TempDir,
    _mock_server: MockEmbeddingServer,
    _env_guard: EnvGuard,
    directory: String,
    client: RunningService<RoleClient, ()>,
}

impl CanonicalEnv {
    async fn setup() -> Self {
        let workspace_dir = TempDir::new().expect("workspace tempdir");
        let artifact_dir = TempDir::new().expect("artifact tempdir");
        let ws_root = workspace_dir.path().join("ws");
        let ext_root = workspace_dir.path().join("ext_dep");
        materialize_canonical_workspace(&ws_root, &ext_root);

        let mock_server = MockEmbeddingServer::start();
        let env_guard = EnvGuard::set_all(&[
            ("RUST_CODE_MCP_OPENROUTER_BASE_URL", &mock_server.base_url),
            ("OPENROUTER_API_KEY", "canonical-test-key"),
            ("RUST_CODE_MCP_OPENROUTER_ENCODING_FORMAT", "float"),
        ]);

        let artifact_root =
            rmc_runtime::ArtifactRoot::open(artifact_dir.path()).expect("open artifact root");
        let runtime = rmc_runtime::RuntimeState::standalone_legacy_cargo(artifact_root)
            .expect("standalone_legacy_cargo runtime")
            .with_profile_registry(
                rmc_tools_test_support::on_point_fixture::on_point_profile_registry(),
            );
        let router = rmc_server::SearchToolRouter::with_runtime_state(runtime);

        let (server_io, client_io) = tokio::io::duplex(4 * 1024 * 1024);
        tokio::spawn(async move {
            let service = router.serve(server_io).await.expect("serve MCP router");
            let _ = service.waiting().await;
        });
        let client = ().serve(client_io).await.expect("connect MCP client");

        let directory = ws_root.display().to_string();
        let env = Self {
            _workspace_dir: workspace_dir,
            _artifact_dir: artifact_dir,
            _mock_server: mock_server,
            _env_guard: env_guard,
            directory,
            client,
        };

        // Build real hypergraph snapshot, warm embeddings, and index BM25 via unified `workspace(action="prepare")`.
        let build = env
            .call_json(
                "workspace",
                json!({
                    "workspace": env.directory,
                    "action": "prepare",
                    "force_rebuild": true,
                    "embed_items": true,
                    "embedding_profile": PROFILE,
                }),
            )
            .await;
        assert!(
            build["embedded_items"].as_u64().unwrap_or(0) > 0,
            "workspace(action=prepare) must embed items via mock server: {build:#}"
        );
        assert_eq!(
            build["bm25"]["outcome"], "indexed",
            "workspace(action=prepare) must refresh BM25 index: {build:#}"
        );

        env
    }

    async fn call_raw(&self, name: &'static str, args: Value) -> CallToolResult {
        let arguments = args.as_object().cloned();
        let mut request = CallToolRequestParams::new(Cow::Borrowed(name));
        if let Some(arguments) = arguments {
            request = request.with_arguments(arguments);
        }
        let result = self
            .client
            .call_tool(request)
            .await
            .unwrap_or_else(|err| panic!("MCP call `{name}` failed: {err:?}"));
        assert_ne!(
            result.is_error,
            Some(true),
            "MCP call `{name}` returned tool error: {result:?}"
        );
        result
    }

    async fn call_text(&self, name: &'static str, args: Value) -> String {
        let result = self.call_raw(name, args).await;
        result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.clone())
            .unwrap_or_else(|| panic!("tool `{name}` returned no text content: {result:?}"))
    }

    async fn call_json(&self, name: &'static str, args: Value) -> Value {
        let text = self.call_text(name, args).await;
        serde_json::from_str(&text)
            .unwrap_or_else(|err| panic!("tool `{name}` returned non-JSON ({err}): {text}"))
    }

    async fn discover(&self, mode: &str, params: Value) -> Value {
        self.discover_with_opts(mode, params, json!({})).await
    }

    async fn discover_envelope(&self, mode: &str, params: Value) -> Value {
        let req = json!({
            "workspace": self.directory,
            "request": {
                "mode": mode,
                "params": params,
            }
        });
        let env = self.call_json("discover", req).await;
        assert_eq!(
            env["v"], 2,
            "on-point slice 6c, the lean envelope: v 2 is rmc.canonical-envelope.v2: {env:#}"
        );
        env
    }

    async fn discover_with_opts(&self, mode: &str, params: Value, opts: Value) -> Value {
        let mut req = json!({
            "workspace": self.directory,
            "request": {
                "mode": mode,
                "params": params,
            }
        });
        if let (Some(req_obj), Some(opts_obj)) = (req.as_object_mut(), opts.as_object()) {
            for (k, v) in opts_obj {
                req_obj.insert(k.clone(), v.clone());
            }
        }
        let env = self.call_json("discover", req).await;
        assert_eq!(
            env["v"], 2,
            "on-point slice 6c, the lean envelope: v 2 is rmc.canonical-envelope.v2: {env:#}"
        );
        // Envelope v2 (on-point slice 6a): the list's page is the envelope's `page`; the tests
        // read it next to the data.
        let mut data = env["data"].clone();
        data["page"] = env["page"].clone();
        data
    }

    async fn observe(&self, lens: &str, params: Value) -> Value {
        let env = self
            .call_json(
                "observe",
                json!({
                    "workspace": self.directory,
                    "request": {
                        "lens": lens,
                        "params": params,
                    }
                }),
            )
            .await;
        assert_eq!(
            env["v"], 2,
            "on-point slice 6c, the lean envelope: v 2 is rmc.canonical-envelope.v2: {env:#}"
        );
        env["data"].clone()
    }
}

fn candidate_qnames(discover_data: &Value) -> BTreeSet<String> {
    discover_data["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .filter_map(|c| c["qualified_name"].as_str().map(ToString::to_string))
        .collect()
}

fn collect_tree_names(node: &Value, child_key: &str, out: &mut BTreeSet<String>) {
    if let Some(children) = node[child_key].as_array() {
        for child in children {
            // Envelope v2 (on-point slice 6a): a tree node names its function `qualified_name`.
            if let Some(name) = child["qualified_name"].as_str() {
                out.insert(name.to_string());
            }
            collect_tree_names(child, child_key, out);
        }
    }
}

fn collect_tree_edges(node: &Value, child_key: &str, out: &mut BTreeSet<(String, String)>) {
    let Some(parent) = node["qualified_name"].as_str() else {
        return;
    };
    if let Some(children) = node[child_key].as_array() {
        for child in children {
            if let Some(child_name) = child["qualified_name"].as_str() {
                out.insert((parent.to_string(), child_name.to_string()));
            }
            collect_tree_edges(child, child_key, out);
        }
    }
}

/// The exports of an observe response as `(visible name, binding kind, target)`. On-point slice
/// 6b (changed on purpose): an export row sends `visible_name` only for a rename (else it is the
/// last segment of `qualified_name`) and no `namespaces`.
fn expand_observed_exports(exports: &Value) -> BTreeSet<(String, String, Option<String>)> {
    let mut out = BTreeSet::new();
    for entry in exports.as_array().expect("observe exports array") {
        // Envelope v2 (on-point slice 6a): an export row names its node `qualified_name`.
        let target = entry["qualified_name"].as_str().map(ToString::to_string);
        let visible = entry["visible_name"]
            .as_str()
            .map(ToString::to_string)
            .or_else(|| {
                target
                    .as_deref()
                    .and_then(|target| target.rsplit("::").next())
                    .map(ToString::to_string)
            })
            .expect("visible name");
        let binding_kind = entry["binding_kind"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        out.insert((visible, binding_kind, target));
    }
    out
}

// ---------------------------------------------------------------------------
// Live MCP Surface & Standalone Codemap Verification
// ---------------------------------------------------------------------------

async fn verify_mcp_surface_and_codemap(env: &CanonicalEnv) {
    let tools = env
        .client
        .list_all_tools()
        .await
        .expect("list_all_tools over MCP duplex");
    let names: BTreeSet<String> = tools.iter().map(|t| t.name.to_string()).collect();
    #[cfg(feature = "rust-edit")]
    assert_eq!(names.len(), 7, "rust-edit MCP surface: {names:?}");
    #[cfg(not(feature = "rust-edit"))]
    assert_eq!(names.len(), 5, "default MCP surface: {names:?}");

    for retired in [
        "who_calls",
        "who_imports",
        "search",
        "get_similar_code",
        "unsafe_audit",
        "workspace_stats",
        "workspace_files",
        "workspace_read",
        "workspace_search",
        "workspace_instructions",
        "health_check",
        "runtime_status",
        "enforcement_report",
        "build_hypergraph",
        "index_codebase",
        "clear_runtime",
    ] {
        assert!(!names.contains(retired), "retired tool exposed: {retired}");
        let err = env
            .client
            .call_tool(
                CallToolRequestParams::new(Cow::Borrowed(retired)).with_arguments(
                    json!({ "directory": env.directory })
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .expect_err("retired legacy tool must fail dispatch over MCP");
        assert!(
            format!("{err:?}").contains("tool not found") || format!("{err:?}").contains(retired),
            "unexpected error for retired tool {retired}: {err:?}"
        );
    }

    // Standalone build_codemap stays live over MCP (json, mermaid, outline).
    let codemap_raw = env
        .call_raw(
            "build_codemap",
            json!({
                "workspace": env.directory,
                "seed_qualified_names": ["core_lib::calls::leaf_target"],
                "format": "json"
            }),
        )
        .await;
    let codemap_text = codemap_raw.content[0]
        .as_text()
        .expect("codemap json block")
        .text
        .as_str();
    let codemap: Value = serde_json::from_str(codemap_text).expect("codemap JSON");
    assert!(
        codemap["nodes"]
            .as_array()
            .is_some_and(|nodes| !nodes.is_empty()),
        "build_codemap must return nodes: {codemap:#}"
    );
    assert_eq!(
        codemap["token_cost"].as_u64(),
        Some(codemap_text.len().div_ceil(4) as u64),
        "build_codemap(json) must report exact token_cost: {codemap:#}"
    );
    // Compact WireCodemap short hex `nodes[0].id` must round-trip cleanly into `observe(goto)`.
    let first_node = &codemap["nodes"][0];
    let short_id = first_node["id"].as_str().expect("codemap short node id");
    let expected_qname = first_node["qualified_name"]
        .as_str()
        .expect("codemap qualified_name");
    assert!(
        (8..=64).contains(&short_id.len()) && short_id.len() < 64,
        "expected compact short hex id on small fixture, got {short_id:?}"
    );
    let observed = env.observe("goto", json!({ "node_id": short_id })).await;
    assert_eq!(
        observed["focal_node"]["qualified_name"].as_str(),
        Some(expected_qname),
        "build_codemap(json) short node_id `{short_id}` must resolve to `{expected_qname}` in observe(goto): {observed:#}"
    );

    for (format, block_key, needle) in [
        ("mermaid", "mermaid_block", "flowchart LR\n"),
        ("outline", "outline_block", "core_lib::calls::leaf_target"),
    ] {
        let raw = env
            .call_raw(
                "build_codemap",
                json!({
                    "workspace": env.directory,
                    "seed_qualified_names": [
                        "core_lib::calls::leaf_target",
                        "core_lib::calls::nonexistent_seed"
                    ],
                    "format": format
                }),
            )
            .await;
        assert_eq!(
            raw.content.len(),
            2,
            "build_codemap({format}) must emit 2 blocks"
        );
        let b0 = raw.content[0]
            .as_text()
            .expect("metadata block")
            .text
            .as_str();
        let b1 = raw.content[1]
            .as_text()
            .expect("rendered block")
            .text
            .as_str();
        let meta: Value = serde_json::from_str(b0).expect("metadata JSON");
        assert_eq!(meta["format"], format);
        assert_eq!(meta[block_key], 1);
        assert!(meta["diagnostics"].as_array().is_some_and(|d| {
            d.iter().any(|item| {
                item.as_str()
                    .is_some_and(|s| s.contains("nonexistent_seed"))
            })
        }));
        assert_eq!(
            meta["token_cost"].as_u64(),
            Some((b0.len() + b1.len()).div_ceil(4) as u64)
        );
        assert!(b1.contains(needle), "build_codemap({format}) block 1: {b1}");
    }
}

// ---------------------------------------------------------------------------
// 40 Canonical Capability Verifiers (01..=40)
// ---------------------------------------------------------------------------

async fn verify_01_call_graph(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::top_caller",
                "depth": 3,
                "detail": "debug"
            }),
        )
        .await;
    let mut obs_edges = BTreeSet::new();
    collect_tree_edges(&obs["callgraph"]["callees_tree"], "callees", &mut obs_edges);
    assert_eq!(
        obs_edges,
        BTreeSet::from([
            (
                "core_lib::calls::top_caller".to_string(),
                "core_lib::calls::shared_mid".to_string(),
            ),
            (
                "core_lib::calls::shared_mid".to_string(),
                "core_lib::calls::branch_a".to_string(),
            ),
            (
                "core_lib::calls::shared_mid".to_string(),
                "core_lib::calls::leaf_target".to_string(),
            ),
            (
                "core_lib::calls::branch_a".to_string(),
                "core_lib::calls::leaf_target".to_string(),
            ),
        ]),
        "01 call_graph parent->child topology mismatch"
    );

    // Outgoing non-call references in call trees: default false stops at `ref_helper`,
    // whereas `include_references: true` follows `ref_helper -> CALL_LIMIT`.
    let obs_no_refs = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::ref_entry",
                "depth": 3,
                "detail": "debug"
            }),
        )
        .await;
    let mut no_ref_edges = BTreeSet::new();
    collect_tree_edges(
        &obs_no_refs["callgraph"]["callees_tree"],
        "callees",
        &mut no_ref_edges,
    );
    assert!(
        no_ref_edges.contains(&(
            "core_lib::calls::ref_entry".to_string(),
            "core_lib::calls::ref_helper".to_string(),
        )),
        "01 default call_graph missing ref_entry -> ref_helper: {no_ref_edges:?}"
    );
    assert!(
        !no_ref_edges.contains(&(
            "core_lib::calls::ref_helper".to_string(),
            "core_lib::calls::CALL_LIMIT".to_string(),
        )),
        "01 default call_graph must exclude non-call reference CALL_LIMIT: {no_ref_edges:?}"
    );

    let obs_with_refs = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::ref_entry",
                "depth": 3,
                "include_references": true,
                "detail": "debug"
            }),
        )
        .await;
    let mut with_ref_edges = BTreeSet::new();
    collect_tree_edges(
        &obs_with_refs["callgraph"]["callees_tree"],
        "callees",
        &mut with_ref_edges,
    );
    assert!(
        with_ref_edges.contains(&(
            "core_lib::calls::ref_helper".to_string(),
            "core_lib::calls::CALL_LIMIT".to_string(),
        )),
        "01 include_references=true must include ref_helper -> CALL_LIMIT: {with_ref_edges:?}"
    );

    // Reverse direction on non-callable target `CALL_LIMIT` with `include_references: true`.
    let obs_rev = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::CALL_LIMIT",
                "depth": 2,
                "include_references": true,
                "detail": "debug"
            }),
        )
        .await;
    let mut rev_callers = BTreeSet::new();
    collect_tree_names(
        &obs_rev["callgraph"]["callers_tree"],
        "callers",
        &mut rev_callers,
    );
    assert!(
        rev_callers.contains("core_lib::calls::ref_helper"),
        "01 reverse include_references=true missing ref_helper: {rev_callers:?}"
    );
    assert!(
        rev_callers.contains("core_lib::calls::ref_entry"),
        "01 reverse include_references=true missing transitive ref_entry: {rev_callers:?}"
    );
}

async fn verify_02_callers_in_crate(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::leaf_target",
                "caller_crate": "app_bin",
                "detail": "debug"
            }),
        )
        .await;
    let obs_callers: BTreeSet<String> = obs["callgraph"]["callers"]
        .as_array()
        .expect("obs callers")
        .iter()
        .filter_map(|c| {
            c["caller"]["qualified_name"]
                .as_str()
                .map(ToString::to_string)
        })
        .collect();
    assert_eq!(
        obs_callers,
        BTreeSet::from(["app_bin::cross_crate_caller".to_string()]),
        "02 callers_in_crate mismatch"
    );
    // `caller_crate` must also constrain `typed_calls.incoming` (both typed sites and legacy records).
    let incoming = &obs["callgraph"]["typed_calls"]["incoming"];
    if let Some(sites) = incoming["sites"].as_array() {
        for site in sites {
            let caller = site["caller"]["qualified_name"]
                .as_str()
                .unwrap_or_default();
            assert!(
                caller.starts_with("app_bin::"),
                "02 typed_calls.incoming.sites leaked non-app_bin caller: {site:#}"
            );
        }
    }
    if let Some(legacy_records) = incoming["legacy_records"].as_array() {
        for rec in legacy_records {
            let caller = rec["caller"]["qualified_name"].as_str().unwrap_or_default();
            assert!(
                caller.starts_with("app_bin::"),
                "02 typed_calls.incoming.legacy_records leaked non-app_bin caller: {rec:#}"
            );
        }
    }
}

async fn verify_03_calls_from(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::shared_mid",
                "detail": "debug"
            }),
        )
        .await;
    let obs_callees: BTreeSet<String> = obs["callgraph"]["callees"]
        .as_array()
        .expect("obs callees")
        .iter()
        .filter_map(|c| {
            c["callee"]["qualified_name"]
                .as_str()
                .map(ToString::to_string)
        })
        .collect();
    assert_eq!(
        obs_callees,
        BTreeSet::from([
            "core_lib::calls::branch_a".to_string(),
            "core_lib::calls::leaf_target".to_string(),
        ]),
        "03 calls_from mismatch"
    );
}

async fn verify_04_channel_capacity_audit(env: &CanonicalEnv) {
    let disc_all = env
        .discover(
            "structural",
            json!({
                "role": "unbounded_channel",
                "scope": { "crate_name": "core_lib" },
                "include_bounded": true
            }),
        )
        .await;
    let disc_unbounded_only = env
        .discover(
            "structural",
            json!({
                "role": "unbounded_channel",
                "scope": { "crate_name": "core_lib" }
            }),
        )
        .await;

    let disc_pairs: BTreeSet<(String, bool)> = disc_all["candidates"]
        .as_array()
        .expect("disc channel findings")
        .iter()
        .map(|c| {
            (
                c["details"]["channel_kind"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                c["details"]["bounded"].as_bool().unwrap_or(false),
            )
        })
        .collect();
    assert!(
        disc_pairs.iter().any(|(_, b)| *b),
        "04 include_bounded=true must include bounded channel: {disc_pairs:?}"
    );
    assert!(
        disc_pairs.iter().any(|(_, b)| !*b),
        "04 include_bounded=true must include unbounded channel: {disc_pairs:?}"
    );
    let unbounded = disc_unbounded_only["candidates"]
        .as_array()
        .expect("unbounded only");
    assert!(
        !unbounded.is_empty(),
        "04 expected unbounded channel finding"
    );
    assert!(
        unbounded.iter().all(|c| c["details"]["bounded"] == false),
        "04 default unbounded_channel must exclude bounded channels"
    );
}

async fn verify_05_crate_dependency_metric(env: &CanonicalEnv) {
    let disc = env
        .discover("structural_summary", json!({ "role": "crate_metrics" }))
        .await;
    let disc_map: BTreeMap<String, (u64, u64)> =
        disc["summary"]["structural_aggregate"]["rows"]["metrics"]
            .as_array()
            .expect("disc metrics")
            .iter()
            .map(|m| {
                (
                    // Envelope v2: a metrics row names its crate `qualified_name`.
                    m["qualified_name"].as_str().expect("crate").to_string(),
                    (
                        m["metrics"]["afferent"].as_u64().unwrap_or(0),
                        m["metrics"]["efferent"].as_u64().unwrap_or(0),
                    ),
                )
            })
            .collect();
    assert_eq!(
        disc_map.get("core_lib"),
        Some(&(1, 0)),
        "05 core_lib coupling: {disc_map:?}"
    );
    assert_eq!(
        disc_map.get("app_bin"),
        Some(&(0, 1)),
        "05 app_bin coupling: {disc_map:?}"
    );
}

async fn verify_06_crate_edges(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "structural_summary",
            json!({ "role": "crate_edges", "include_symbols": true }),
        )
        .await;
    let edges = disc["summary"]["structural_aggregate"]["rows"]["edges"]
        .as_array()
        .expect("disc edges");
    let disc_edges: BTreeSet<(String, String)> = edges
        .iter()
        .map(|e| {
            (
                e["consumer"]["qualified_name"]
                    .as_str()
                    .unwrap()
                    .to_string(),
                e["producer"]["qualified_name"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(
        disc_edges,
        BTreeSet::from([("app_bin".to_string(), "core_lib".to_string())]),
        "06 crate_edges mismatch"
    );

    // Default `include_symbols: true` caps at 20 and reports the full total (> 20).
    let edge = &edges[0];
    let page1_syms = edge["symbols"].as_array().expect("page 1 symbols");
    // Envelope v2 (on-point slice 6a): the cut symbol list's page is `symbols_page`.
    let total = edge["symbols_page"]["total"]
        .as_u64()
        .expect("symbols_page.total") as usize;
    assert_eq!(page1_syms.len(), 20, "06 default symbol cap is 20");
    assert_eq!(edge["symbols_page"]["returned"], 20);
    assert_eq!(edge["symbols_page"]["has_more"], true);
    assert!(
        total >= 25,
        "06 expected >= 25 symbols on app_bin -> core_lib edge; got {total}"
    );

    // Second page via `symbol_offset: 20, symbol_limit: 20` retrieves the tail cleanly.
    let disc_page2 = env
        .discover(
            "structural_summary",
            json!({
                "role": "crate_edges",
                "include_symbols": true,
                "symbol_offset": 20,
                "symbol_limit": 20
            }),
        )
        .await;
    let edge_p2 = &disc_page2["summary"]["structural_aggregate"]["rows"]["edges"][0];
    let page2_syms = edge_p2["symbols"].as_array().expect("page 2 symbols");
    assert_eq!(page2_syms.len(), total - 20, "{edge_p2:#}");
    assert_eq!(edge_p2["symbols_page"]["offset"], 20);
    assert_eq!(edge_p2["symbols_page"]["returned"], total - 20);
    assert_eq!(edge_p2["symbols_page"]["total"], total);

    // Unlimited via `symbol_limit: 0` retrieves every symbol on the edge without truncation.
    let disc_all = env
        .discover(
            "structural_summary",
            json!({
                "role": "crate_edges",
                "include_symbols": true,
                "symbol_limit": 0
            }),
        )
        .await;
    let edge_all = &disc_all["summary"]["structural_aggregate"]["rows"]["edges"][0];
    let all_syms = edge_all["symbols"].as_array().expect("all symbols");
    assert_eq!(all_syms.len(), total, "{edge_all:#}");
    assert!(
        edge_all.get("symbols_page").is_none(),
        "06 symbol_limit=0 must not emit symbols_page: {edge_all:#}"
    );
    let sym_names = |rows: &[Value]| -> Vec<String> {
        rows.iter()
            .map(|r| r["qualified_name"].as_str().unwrap().to_string())
            .collect()
    };
    let mut combined = sym_names(page1_syms);
    combined.extend(sym_names(page2_syms));
    assert_eq!(
        combined,
        sym_names(all_syms),
        "06 paged symbol slices must reconstruct symbol_limit=0 losslessly"
    );
}

async fn verify_07_crate_types(env: &CanonicalEnv) {
    let disc_prod = env
        .discover(
            "list_contents",
            json!({
                "target": { "qualified_name": "core_lib" },
                "recursive": true,
                "item_kinds": ["struct", "enum", "union", "trait", "type_alias"],
                "include_tests": false
            }),
        )
        .await;
    let disc_prod_names = candidate_qnames(&disc_prod);
    for expected in [
        "core_lib::api::DualName",
        "core_lib::model::CollidingName",
        "core_lib::model::PrivNoDerive",
        "core_lib::model::SharedToken",
        "core_lib::model::Status",
        "core_lib::model::UndocNoDerive",
    ] {
        assert!(
            disc_prod_names.contains(expected),
            "07 missing {expected} in {disc_prod_names:?}"
        );
    }
    assert!(!disc_prod_names.contains("core_lib::tests::TestOnlyStruct"));

    let disc_with_tests = env
        .discover(
            "list_contents",
            json!({
                "target": { "qualified_name": "core_lib" },
                "recursive": true,
                "item_kinds": ["struct", "enum", "union", "trait", "type_alias"],
                "include_tests": true
            }),
        )
        .await;
    assert!(
        candidate_qnames(&disc_with_tests).contains("core_lib::tests::TestOnlyStruct"),
        "07 list_contents(include_tests=true) must surface test-only struct"
    );
}

async fn verify_08_dead_pub_in_crate(env: &CanonicalEnv) {
    let disc_default = env
        .discover(
            "structural",
            json!({
                "role": "dead_pub",
                "scope": { "crate_name": "core_lib" }
            }),
        )
        .await;
    assert_eq!(
        disc_default["page"]["limit"], 15,
        "08 default structural limit is 15"
    );
    assert_eq!(
        disc_default["page"]["has_more"], true,
        "08 core_lib has >15 dead_pub items so default page must signal has_more"
    );

    let disc = env
        .discover_with_opts(
            "structural",
            json!({
                "role": "dead_pub",
                "scope": { "crate_name": "core_lib" }
            }),
            json!({ "limit": 50 }),
        )
        .await;
    let disc_names = candidate_qnames(&disc);
    assert!(
        disc_names.contains("core_lib::model::unused_pub_fn"),
        "08 missing unused_pub_fn: {disc_names:?}"
    );
    assert!(
        !disc_names.contains("core_lib::calls::leaf_target"),
        "08 cross-crate used leaf_target must not be dead_pub: {disc_names:?}"
    );
}

async fn verify_09_dead_pub_report(env: &CanonicalEnv) {
    let disc = env
        .discover_with_opts(
            "structural_summary",
            json!({ "role": "dead_pub_report", "include_symbols": true }),
            json!({ "limit": 50 }),
        )
        .await;
    let disc_names = candidate_qnames(&disc);
    assert!(
        disc_names.contains("core_lib::model::unused_pub_fn"),
        "09 dead_pub_report missing unused_pub_fn: {disc_names:?}"
    );
}

async fn verify_10_derive_audit(env: &CanonicalEnv) {
    let disc_pub = env
        .discover(
            "structural",
            json!({
                "role": "missing_required_derive",
                "scope": { "crate_name": "core_lib" },
                "required_derives": ["Debug"],
                "pub_only": true
            }),
        )
        .await;
    let pub_set = candidate_qnames(&disc_pub);
    assert!(pub_set.contains("core_lib::model::UndocNoDerive"));
    assert!(!pub_set.contains("core_lib::model::PrivNoDerive"));

    let disc_all = env
        .discover(
            "structural",
            json!({
                "role": "missing_required_derive",
                "scope": { "crate_name": "core_lib" },
                "required_derives": ["Debug"],
                "pub_only": false
            }),
        )
        .await;
    let all_set = candidate_qnames(&disc_all);
    assert!(all_set.contains("core_lib::model::UndocNoDerive"));
    assert!(all_set.contains("core_lib::model::PrivNoDerive"));
}

async fn verify_11_enum_variants(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "list_contents",
            json!({ "target": { "qualified_name": "core_lib::model::Status" } }),
        )
        .await;
    let obs = env
        .observe(
            "goto",
            json!({ "qualified_name": "core_lib::model::Status", "detail": "debug" }),
        )
        .await;
    let expected = BTreeSet::from([
        "core_lib::model::Status::Failed".to_string(),
        "core_lib::model::Status::Pending".to_string(),
        "core_lib::model::Status::Ready".to_string(),
    ]);
    let obs_set: BTreeSet<String> = obs["neighbors"]
        .as_array()
        .expect("obs neighbors")
        .iter()
        .filter(|n| n["relation"] == "enum_variant")
        .filter_map(|n| n["qualified_name"].as_str().map(ToString::to_string))
        .collect();
    assert_eq!(
        candidate_qnames(&disc),
        expected,
        "11 discover enum_variants"
    );
    assert_eq!(obs_set, expected, "11 observe enum_variants");
}

async fn verify_12_fn_body_audit(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "structural",
            json!({
                "role": "function_body_pattern",
                "scope": { "crate_name": "core_lib" },
                "patterns": ["unwrap"]
            }),
        )
        .await;
    let disc_set: BTreeSet<(String, String)> = disc["candidates"]
        .as_array()
        .expect("disc fn_body")
        .iter()
        .map(|c| {
            (
                c["qualified_name"].as_str().unwrap_or_default().to_string(),
                c["details"]["pattern"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(
        disc_set,
        BTreeSet::from([(
            "core_lib::audits::unwrap_value".to_string(),
            "unwrap".to_string(),
        )]),
        "12 fn_body_audit mismatch"
    );
}

async fn verify_13_forbidden_dependency_check(env: &CanonicalEnv) {
    let canon_rules = json!([
        {
            "consumer": "app_*",
            "producer": "core_*",
            "severity": "error",
            "message": "app must not import core directly"
        }
    ]);
    let disc = env
        .discover(
            "structural_summary",
            json!({
                "role": "forbidden_dependencies",
                "rules": canon_rules
            }),
        )
        .await;
    let disc_violations = disc["summary"]["structural_aggregate"]["rows"]["violations"]
        .as_array()
        .expect("disc violations");
    assert_eq!(disc_violations.len(), 1, "{disc:#}");
    assert_eq!(
        disc["summary"]["structural_aggregate"]["rows"]["totals"]["violation_count"],
        1
    );
    assert_eq!(disc_violations[0]["consumer"]["qualified_name"], "app_bin");
    assert_eq!(disc_violations[0]["producer"]["qualified_name"], "core_lib");
    assert_eq!(
        disc_violations[0]["message"],
        "app must not import core directly"
    );
}

async fn verify_14_function_signature(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "goto",
            json!({ "qualified_name": "core_lib::sigs::async_compute" }),
        )
        .await;
    let disc = env
        .discover(
            "by_signature",
            json!({
                "scope": { "crate_name": "core_lib" },
                "is_async": true
            }),
        )
        .await;
    let obs_sig = obs["focal_node"]["signature"]
        .as_str()
        .expect("observe signature");
    assert!(
        obs_sig.contains("async fn") && obs_sig.contains("Result<u32, String>"),
        "{obs_sig}"
    );
    let disc_row = disc["candidates"]
        .as_array()
        .expect("by_signature candidates")
        .iter()
        .find(|c| c["qualified_name"] == "core_lib::sigs::async_compute")
        .expect("async_compute in by_signature");
    let disc_sig = disc_row["signature"].as_str().expect("disc signature");
    assert!(
        disc_sig.contains("async fn") && disc_sig.contains("Result<u32, String>"),
        "{disc_sig}"
    );
}

async fn verify_15_functions_with_filter(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "by_signature",
            json!({
                "scope": { "crate_name": "core_lib" },
                "min_param_count": 2
            }),
        )
        .await;
    let disc_set = candidate_qnames(&disc);
    assert!(disc_set.contains("core_lib::sigs::async_compute"));
    assert!(disc_set.contains("core_lib::sigs::inner::inner_fn"));

    let disc_mod = env
        .discover(
            "by_signature",
            json!({
                "scope": { "crate_name": "core_lib", "module": "core_lib::sigs::inner" },
                "min_param_count": 2
            }),
        )
        .await;
    assert_eq!(
        candidate_qnames(&disc_mod),
        BTreeSet::from(["core_lib::sigs::inner::inner_fn".to_string()])
    );
}

async fn verify_16_get_declared_reexports(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "goto",
            json!({
                "qualified_name": "core_lib::api",
                "exports_kind": "declared",
                "detail": "debug"
            }),
        )
        .await;
    let obs_set = expand_observed_exports(&obs["exports"]);
    assert!(
        obs_set.iter().any(|(name, _, _)| name == "ExportedToken"),
        "16 declared re-exports missing ExportedToken: {obs_set:?}"
    );
    assert!(
        obs_set.iter().any(|(name, _, _)| name == "DualName"),
        "16 declared re-exports missing DualName: {obs_set:?}"
    );
}

async fn verify_17_get_exports(env: &CanonicalEnv) {
    let obs_mod = env
        .observe(
            "goto",
            json!({
                "qualified_name": "core_lib::api",
                "exports_consumer": "app_bin",
                "detail": "debug"
            }),
        )
        .await;
    let mod_exports = expand_observed_exports(&obs_mod["exports"]);
    assert!(
        mod_exports.iter().any(|(name, _, _)| name == "read_token"),
        "17 module exports missing read_token: {mod_exports:?}"
    );
    assert!(
        !mod_exports
            .iter()
            .any(|(name, _, _)| name == "private_api_helper"),
        "17 private helper leaked to external consumer: {mod_exports:?}"
    );

    let obs_crate = env
        .observe(
            "goto",
            json!({
                "qualified_name": "core_lib",
                "exports_consumer": "app_bin",
                "detail": "debug"
            }),
        )
        .await;
    let crate_exports = expand_observed_exports(&obs_crate["exports"]);
    assert!(
        crate_exports
            .iter()
            .any(|(name, _, _)| name == "ExportedToken"),
        "17 crate root exports missing ExportedToken: {crate_exports:?}"
    );
}

async fn verify_18_get_imports(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "core_lib::api",
                "steps": [{ "step": "follow_trail", "kind": "dependencies" }],
                "detail": "debug"
            }),
        )
        .await;
    let mut obs_set = BTreeSet::new();
    for slot in obs["trail"].as_array().expect("dependencies trail") {
        if let Some(imports) = slot["dependency"]["imports"].as_array() {
            for b in imports {
                obs_set.insert((
                    b["visible_name"].as_str().unwrap().to_string(),
                    b["namespace"].as_str().unwrap().to_string(),
                    b["qualified_name"].as_str().map(ToString::to_string),
                ));
            }
        }
    }
    assert!(
        obs_set.iter().any(|(name, _, _)| name == "Status"),
        "18 imports missing Status: {obs_set:?}"
    );
    assert!(
        obs_set.iter().any(|(name, _, _)| name == "ExportedToken"),
        "18 imports missing ExportedToken: {obs_set:?}"
    );
}

async fn verify_19_get_reexports(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "goto",
            json!({
                "qualified_name": "core_lib::api",
                "exports_consumer": "app_bin",
                "exports_kind": "reexports",
                "detail": "debug"
            }),
        )
        .await;
    let obs_set = expand_observed_exports(&obs["exports"]);
    assert!(
        obs_set.iter().any(|(name, _, _)| name == "ExportedToken"),
        "19 reexports missing ExportedToken: {obs_set:?}"
    );
    assert!(
        !obs_set.iter().any(|(name, _, _)| name == "read_token"),
        "19 non-reexport item appeared in reexports: {obs_set:?}"
    );
}

async fn verify_20_get_similar_code(env: &CanonicalEnv) {
    let disc = env
        .discover_with_opts(
            "by_content",
            json!({
                "query": "parse_header http_header",
                "kind": "semantic",
                "embedding_profile": PROFILE
            }),
            json!({ "limit": 3 }),
        )
        .await;
    assert_eq!(
        candidate_qnames(&disc),
        BTreeSet::from([
            "core_lib::sim::parse_header_a".to_string(),
            "core_lib::sim::parse_header_b".to_string(),
            "core_lib::sim::parse_header_c".to_string(),
        ]),
        "20 discover.by_content(semantic) must return all 3 parse_header_* functions"
    );
}

async fn verify_21_item_attributes(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "goto",
            json!({ "qualified_name": "core_lib::sigs::async_compute" }),
        )
        .await;
    let obs_attrs: BTreeSet<String> = obs["focal_node"]["attributes"]
        .as_array()
        .expect("obs attributes")
        .iter()
        .filter_map(|a| a.as_str().map(ToString::to_string))
        .collect();
    assert!(
        obs_attrs.iter().any(|a| a.contains("inline")),
        "21 missing inline attribute: {obs_attrs:?}"
    );
    assert!(
        obs_attrs.iter().any(|a| a.contains("must_use")),
        "21 missing must_use attribute: {obs_attrs:?}"
    );
}

async fn verify_22_items_with_attribute(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "by_attribute",
            json!({
                "pattern": "inline",
                "scope": { "crate_name": "core_lib" }
            }),
        )
        .await;
    let disc_set = candidate_qnames(&disc);
    assert_eq!(
        disc_set,
        BTreeSet::from([
            "core_lib::sigs::async_compute".to_string(),
            "core_lib::sigs::inner::inner_fn".to_string(),
            "core_lib::sigs::sync_helper".to_string(),
        ]),
        "22 by_attribute mismatch"
    );

    let disc_mod = env
        .discover(
            "by_attribute",
            json!({
                "pattern": "inline",
                "scope": { "crate_name": "core_lib", "module": "core_lib::sigs::inner" }
            }),
        )
        .await;
    assert_eq!(
        candidate_qnames(&disc_mod),
        BTreeSet::from(["core_lib::sigs::inner::inner_fn".to_string()])
    );
}

async fn verify_23_missing_docs_audit(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "structural",
            json!({
                "role": "missing_docs",
                "scope": { "crate_name": "core_lib" }
            }),
        )
        .await;
    assert!(
        candidate_qnames(&disc).contains("core_lib::model::UndocNoDerive"),
        "23 missing_docs missing UndocNoDerive"
    );
}

async fn verify_24_module_dependencies(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "core_lib::api",
                "steps": [{ "step": "follow_trail", "kind": "dependencies" }],
                "detail": "debug"
            }),
        )
        .await;
    let obs_set: BTreeSet<(String, u64, u64)> = obs["trail"]
        .as_array()
        .expect("obs dependencies trail")
        .iter()
        .filter(|s| s["dependency"]["self_module"] != true)
        .map(|s| {
            (
                s["qualified_name"].as_str().unwrap().to_string(),
                s["dependency"]["import_count"].as_u64().unwrap_or(0),
                s["dependency"]["usage_count"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert!(
        obs_set
            .iter()
            .any(|(m, imp, _)| m == "core_lib::model" && *imp > 0),
        "24 module_dependencies missing core_lib::model: {obs_set:?}"
    );
}

async fn verify_25_module_tree(env: &CanonicalEnv) {
    let disc_prod = env
        .discover_with_opts(
            "list_contents",
            json!({
                "target": { "qualified_name": "core_lib" },
                "include_modules": true,
                "recursive": true,
                "include_tests": false
            }),
            json!({ "limit": 200 }),
        )
        .await;
    let disc_prod_nodes = candidate_qnames(&disc_prod);
    assert!(disc_prod_nodes.contains("core_lib::sigs::inner"));
    assert!(!disc_prod_nodes.contains("core_lib::tests"));

    let disc_all = env
        .discover_with_opts(
            "list_contents",
            json!({
                "target": { "qualified_name": "core_lib" },
                "include_modules": true,
                "recursive": true,
                "include_tests": true
            }),
            json!({ "limit": 200 }),
        )
        .await;
    let disc_all_nodes = candidate_qnames(&disc_all);
    assert!(disc_prod_nodes.is_subset(&disc_all_nodes));
    assert!(disc_all_nodes.contains("core_lib::tests"));
    assert!(disc_all_nodes.contains("core_lib::tests::TestOnlyStruct"));
    assert!(disc_all_nodes.contains("core_lib::tests::test_only_fn"));
}

async fn verify_26_mut_static_audit(env: &CanonicalEnv) {
    let disc = env
        .discover("structural", json!({ "role": "mut_static" }))
        .await;
    assert_eq!(
        candidate_qnames(&disc),
        BTreeSet::from(["core_lib::audits::GLOBAL_COUNTER".to_string()]),
        "26 mut_static mismatch"
    );
}

async fn verify_27_overlaps(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "structural_summary",
            json!({ "role": "name_collisions", "include_symbols": true }),
        )
        .await;
    let disc_types: BTreeSet<String> = disc["summary"]["structural_aggregate"]["rows"]["findings"]
        .as_array()
        .expect("disc collisions")
        .iter()
        .filter(|c| c["finding"] == "cross_crate_type_collision")
        .filter_map(|c| c["name"].as_str().map(ToString::to_string))
        .collect();
    assert!(
        disc_types.contains("CollidingName"),
        "27 name_collisions missing CollidingName: {disc_types:?}"
    );
}

async fn verify_28_pub_use_pub_type_audit(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "structural",
            json!({
                "role": "pub_use_pub_type",
                "scope": { "crate_name": "core_lib" }
            }),
        )
        .await;
    assert_eq!(
        candidate_qnames(&disc),
        BTreeSet::from(["core_lib::api::DualName".to_string()]),
        "28 pub_use_pub_type mismatch"
    );
}

async fn verify_29_re_export_chain(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "core_lib::model::SharedToken",
                "steps": [{ "step": "follow_trail", "kind": "re_export_chain" }],
                "detail": "debug"
            }),
        )
        .await;
    let obs_links: BTreeSet<String> = obs["trail"]
        .as_array()
        .expect("obs re_export_chain trail")
        .iter()
        .filter_map(|s| s["qualified_name"].as_str().map(ToString::to_string))
        .collect();
    assert!(
        obs_links.contains("core_lib::api::ExportedToken"),
        "29 re_export_chain missing core_lib::api::ExportedToken: {obs_links:?}"
    );
    assert!(
        obs_links.contains("core_lib::ExportedToken"),
        "29 re_export_chain missing core_lib::ExportedToken: {obs_links:?}"
    );
}

async fn verify_30_recursion_check(env: &CanonicalEnv) {
    let extract_cycles = |resp: &Value| -> BTreeSet<BTreeSet<String>> {
        resp["candidates"]
            .as_array()
            .expect("disc cycles")
            .iter()
            .map(|c| {
                c["details"]["cycle"]
                    .as_array()
                    .expect("cycle")
                    .iter()
                    .filter_map(|f| f.as_str().map(ToString::to_string))
                    .collect()
            })
            .collect()
    };

    // Default max_cycle_length=5 finds the 2-function cycle and misses the 6-function cycle.
    let disc_default = env
        .discover(
            "structural",
            json!({
                "role": "recursion",
                "scope": { "crate_name": "core_lib" }
            }),
        )
        .await;
    let cycle2 = BTreeSet::from([
        "core_lib::calls::rec_a".to_string(),
        "core_lib::calls::rec_b".to_string(),
    ]);
    assert_eq!(
        extract_cycles(&disc_default),
        BTreeSet::from([cycle2.clone()]),
        "30 default recursion (max_cycle_length=5) mismatch"
    );

    // Explicit `max_cycle_length: 6` detects both the 2-function and 6-function cycles.
    let disc_six = env
        .discover(
            "structural",
            json!({
                "role": "recursion",
                "scope": { "crate_name": "core_lib" },
                "max_cycle_length": 6
            }),
        )
        .await;
    let cycle6 = BTreeSet::from([
        "core_lib::calls::cyc_1".to_string(),
        "core_lib::calls::cyc_2".to_string(),
        "core_lib::calls::cyc_3".to_string(),
        "core_lib::calls::cyc_4".to_string(),
        "core_lib::calls::cyc_5".to_string(),
        "core_lib::calls::cyc_6".to_string(),
    ]);
    assert_eq!(
        extract_cycles(&disc_six),
        BTreeSet::from([cycle2, cycle6]),
        "30 recursion with max_cycle_length=6 must find the 6-function cycle"
    );
}

async fn verify_31_recursive_callers_count(env: &CanonicalEnv) {
    let obs_branch = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::branch_a",
                "depth": 2,
                "detail": "debug"
            }),
        )
        .await;
    let mut obs_branch_callers = BTreeSet::new();
    collect_tree_names(
        &obs_branch["callgraph"]["callers_tree"],
        "callers",
        &mut obs_branch_callers,
    );
    assert_eq!(
        obs_branch_callers,
        BTreeSet::from([
            "core_lib::calls::shared_mid".to_string(),
            "core_lib::calls::top_caller".to_string(),
        ])
    );

    let obs_prod = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::leaf_target",
                "depth": 2,
                "detail": "debug"
            }),
        )
        .await;
    let mut obs_prod_callers = BTreeSet::new();
    collect_tree_names(
        &obs_prod["callgraph"]["callers_tree"],
        "callers",
        &mut obs_prod_callers,
    );
    assert_eq!(
        obs_prod_callers,
        BTreeSet::from([
            "app_bin::cross_crate_caller".to_string(),
            "core_lib::calls::branch_a".to_string(),
            "core_lib::calls::shared_mid".to_string(),
            "core_lib::calls::top_caller".to_string(),
        ]),
        "31 diamond DFS + RoleFilter production callers mismatch"
    );

    let obs_all = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::leaf_target",
                "depth": 2,
                "include_tests": true,
                "detail": "debug"
            }),
        )
        .await;
    let mut obs_all_callers = BTreeSet::new();
    collect_tree_names(
        &obs_all["callgraph"]["callers_tree"],
        "callers",
        &mut obs_all_callers,
    );
    assert_eq!(
        obs_all_callers,
        BTreeSet::from([
            "app_bin::cross_crate_caller".to_string(),
            "core_lib::calls::branch_a".to_string(),
            "core_lib::calls::shared_mid".to_string(),
            "core_lib::calls::top_caller".to_string(),
            "core_lib::tests::test_only_fn".to_string(),
        ]),
        "31 copies_of + include_tests=true callers mismatch"
    );
}

async fn verify_32_search(env: &CanonicalEnv) {
    for kind in ["text", "semantic", "hybrid"] {
        let disc = env
            .discover_with_opts(
                "by_content",
                json!({
                    "query": "parse_header_a",
                    "kind": kind,
                    "embedding_profile": PROFILE
                }),
                json!({ "limit": 5 }),
            )
            .await;
        let names = candidate_qnames(&disc);
        assert!(
            names.contains("core_lib::sim::parse_header_a"),
            "32 discover.by_content({kind}) missing parse_header_a: {names:?}"
        );
    }
}

async fn verify_33_semantic_overlaps(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "cluster",
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "core_lib" },
                "threshold": 0.90,
                "output_mode": "clusters",
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        candidate_qnames(&disc),
        BTreeSet::from([
            "core_lib::sim::matrix_math_alpha".to_string(),
            "core_lib::sim::matrix_math_beta".to_string(),
            "core_lib::sim::parse_header_a".to_string(),
            "core_lib::sim::parse_header_b".to_string(),
            "core_lib::sim::parse_header_c".to_string(),
        ]),
        "33 cluster (clusters) member mismatch"
    );

    // On-point slice 5a (defect `01 I-8`): `offset` and `limit` count the member rows of one list,
    // so limit=2 gives the first 2 members of the first cluster (size 3), `has_more` says that the
    // list goes on, `summary.clusters` gives that cluster with its member_count 3, and
    // total_match_count stays 5. (The page held the whole first cluster: this check was changed
    // with the fix.)
    let disc_paged = env
        .discover_with_opts(
            "cluster",
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "core_lib" },
                "threshold": 0.90,
                "output_mode": "clusters",
                "embedding_profile": PROFILE
            }),
            json!({ "limit": 2, "offset": 0 }),
        )
        .await;
    assert_eq!(
        disc_paged["candidates"].as_array().map(Vec::len),
        Some(2),
        "33 limit=2 gives two member rows: {disc_paged:#}"
    );
    // Envelope v2 (on-point slice 6a): the page is `page` (`total` was `total_match_count`).
    assert_eq!(
        disc_paged["page"]["has_more"], true,
        "33 the member list goes on after the page: {disc_paged:#}"
    );
    assert!(
        disc_paged["page"]["next_cursor"].is_string(),
        "33 a discover page with more rows gives its cursor: {disc_paged:#}"
    );
    assert_eq!(
        disc_paged["summary"]["clusters"][0]["member_count"], 3,
        "33 the page names its cluster and the cluster's size: {disc_paged:#}"
    );
    assert_eq!(
        disc_paged["page"]["total"], 5,
        "33 page.total must count all 5 members across both clusters: {disc_paged:#}"
    );

    let disc_pairs = env
        .discover(
            "cluster",
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "core_lib" },
                "threshold": 0.90,
                "output_mode": "pairs",
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        disc_pairs["page"]["total"], 4,
        "33 cluster (pairs): 3 pairs in cluster 1 + 1 pair in cluster 2 = 4: {disc_pairs:#}"
    );

    // `top_k_per_node: 1` prunes edges in the 3-member triangle before pagination and reports
    // `top_k_cap_reached` with `request_field: "top_k_per_node"`.
    let pruned_env = env
        .discover_envelope(
            "cluster",
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "core_lib" },
                "threshold": 0.90,
                "output_mode": "pairs",
                "top_k_per_node": 1,
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        pruned_env["page"]["total"], 2,
        "33 top_k_per_node=1 must prune 4 qualifying pairs down to 2: {pruned_env:#}"
    );
    let top_k_diag = pruned_env["diagnostics"]
        .as_array()
        .expect("envelope diagnostics")
        .iter()
        .find(|d| d["reason"] == "top_k_cap_reached")
        .expect("expected top_k_cap_reached diagnostic");
    assert_eq!(top_k_diag["cap"]["request_field"], "top_k_per_node");

    // `top_k_per_node: 0` disables per-item pruning and recovers all 4 qualifying pairs.
    let unpruned_env = env
        .discover_envelope(
            "cluster",
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "core_lib" },
                "threshold": 0.90,
                "output_mode": "pairs",
                "top_k_per_node": 0,
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        unpruned_env["page"]["total"], 4,
        "33 top_k_per_node=0 must recover all 4 qualifying pairs: {unpruned_env:#}"
    );
    assert!(
        !unpruned_env["diagnostics"]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .any(|d| d["reason"] == "top_k_cap_reached"),
        "33 top_k_per_node=0 must not emit top_k_cap_reached: {unpruned_env:#}"
    );

    // `purpose: "duplicate_pairs"` defaults to `output_mode: "pairs"` without needing explicit
    // `output_mode`.
    let disc_dupes = env
        .discover(
            "cluster",
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "core_lib" },
                "purpose": "duplicate_pairs",
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        disc_dupes["summary"]["structural_aggregate"]["rows"]["output_mode"], "pairs",
        "33 purpose=duplicate_pairs must default to pairs output_mode: {disc_dupes:#}"
    );
    assert_eq!(
        disc_dupes["page"]["total"], 4,
        "33 purpose=duplicate_pairs must return all 4 high-cosine pairs: {disc_dupes:#}"
    );

    // `purpose: "families"` defaults to `output_mode: "clusters"` and enforces min cluster size >= 3,
    // keeping only the 3-member `parse_header` family and dropping the 2-member `matrix_math` pair.
    let disc_families = env
        .discover(
            "cluster",
            json!({
                "substrate": "functions",
                "scope": { "crate_name": "core_lib" },
                "purpose": "families",
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        disc_families["summary"]["structural_aggregate"]["rows"]["output_mode"], "clusters",
        "33 purpose=families must default to clusters output_mode: {disc_families:#}"
    );
    assert_eq!(
        candidate_qnames(&disc_families),
        BTreeSet::from([
            "core_lib::sim::parse_header_a".to_string(),
            "core_lib::sim::parse_header_b".to_string(),
            "core_lib::sim::parse_header_c".to_string(),
        ]),
        "33 purpose=families must keep only clusters of size >= 3: {disc_families:#}"
    );
}

async fn verify_34_similar_to_item(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "similar_to",
            json!({
                "anchor": { "qualified_name": "core_lib::sim::parse_header_a" },
                "max_results": 2,
                "threshold": 0.90,
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        candidate_qnames(&disc),
        BTreeSet::from([
            "core_lib::sim::parse_header_b".to_string(),
            "core_lib::sim::parse_header_c".to_string(),
        ]),
        "34 similar_to mismatch"
    );

    // max_results=1 must be strictly honored even with default page.limit=20.
    let disc_one = env
        .discover(
            "similar_to",
            json!({
                "anchor": { "qualified_name": "core_lib::sim::parse_header_a" },
                "max_results": 1,
                "threshold": 0.0,
                "embedding_profile": PROFILE
            }),
        )
        .await;
    assert_eq!(
        disc_one["candidates"].as_array().map(Vec::len),
        Some(1),
        "34 similar_to max_results=1 must not be clobbered by default limit=20: {disc_one:#}"
    );
}

async fn verify_35_unsafe_audit(env: &CanonicalEnv) {
    let disc = env
        .discover(
            "structural",
            json!({
                "role": "unsafe",
                "scope": { "crate_name": "core_lib" }
            }),
        )
        .await;
    assert_eq!(
        candidate_qnames(&disc),
        BTreeSet::from(["core_lib::audits::risky_read".to_string()]),
        "35 unsafe mismatch"
    );
}

async fn verify_36_who_calls(env: &CanonicalEnv) {
    let obs_prod = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::leaf_target",
                "detail": "debug"
            }),
        )
        .await;
    let obs_prod_callers: BTreeSet<String> = obs_prod["callgraph"]["callers"]
        .as_array()
        .expect("obs callers")
        .iter()
        .filter_map(|c| {
            c["caller"]["qualified_name"]
                .as_str()
                .map(ToString::to_string)
        })
        .collect();
    assert_eq!(
        obs_prod_callers,
        BTreeSet::from([
            "app_bin::cross_crate_caller".to_string(),
            "core_lib::calls::branch_a".to_string(),
            "core_lib::calls::shared_mid".to_string(),
        ]),
        "36 production callers mismatch"
    );

    let obs_all = env
        .observe(
            "show_callers",
            json!({
                "qualified_name": "core_lib::calls::leaf_target",
                "include_tests": true,
                "detail": "debug"
            }),
        )
        .await;
    let obs_all_callers: BTreeSet<String> = obs_all["callgraph"]["callers"]
        .as_array()
        .expect("obs callers all")
        .iter()
        .filter_map(|c| {
            c["caller"]["qualified_name"]
                .as_str()
                .map(ToString::to_string)
        })
        .collect();
    assert_eq!(
        obs_all_callers,
        BTreeSet::from([
            "app_bin::cross_crate_caller".to_string(),
            "core_lib::calls::branch_a".to_string(),
            "core_lib::calls::shared_mid".to_string(),
            "core_lib::tests::test_only_fn".to_string(),
        ]),
        "36 include_tests=true callers mismatch"
    );
}

async fn verify_37_who_imports(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "core_lib::model::SharedToken",
                "steps": [{ "step": "follow_trail", "kind": "importers" }],
                "detail": "debug"
            }),
        )
        .await;
    let obs_set: BTreeSet<(String, String)> = obs["trail"]
        .as_array()
        .expect("obs importers trail")
        .iter()
        .map(|s| {
            assert!(
                s["binding"].get("from_module").is_none(),
                "37 importer row must omit redundant binding.from_module: {s:#}"
            );
            (
                s["qualified_name"].as_str().unwrap_or_default().to_string(),
                s["binding"]["visible_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    assert!(
        obs_set.contains(&("core_lib::api".to_string(), "ExportedToken".to_string())),
        "37 importers missing core_lib::api::ExportedToken: {obs_set:?}"
    );

    // ExternalSymbol support on `ext_dep::ExternalMarker`.
    let obs_ext = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "ext_dep::ExternalMarker",
                "steps": [{ "step": "follow_trail", "kind": "importers" }],
                "detail": "debug"
            }),
        )
        .await;
    let obs_ext_set: BTreeSet<(String, String)> = obs_ext["trail"]
        .as_array()
        .expect("obs external importers trail")
        .iter()
        .map(|s| {
            assert!(
                s["binding"].get("from_module").is_none(),
                "37 external importer row must omit redundant binding.from_module: {s:#}"
            );
            (
                s["qualified_name"].as_str().unwrap_or_default().to_string(),
                s["binding"]["visible_name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(obs_ext["steps"][0]["scale"], "external_symbol");
    assert_eq!(obs_ext["focal_node"]["node_kind"], "external_symbol");
    assert!(
        obs_ext_set.contains(&("app_bin".to_string(), "ExternalMarker".to_string())),
        "37 expected app_bin to import ext_dep::ExternalMarker: {obs_ext_set:?}"
    );
}

async fn verify_38_who_uses(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "core_lib::model::SharedToken",
                "steps": [{ "step": "follow_trail", "kind": "references" }],
                "detail": "debug"
            }),
        )
        .await;
    let obs_files: BTreeSet<String> = obs["trail"]
        .as_array()
        .expect("obs references trail")
        .iter()
        .filter_map(|s| s["site"]["file"].as_str().map(ToString::to_string))
        .collect();
    assert!(
        obs_files.contains("core_lib/src/api.rs"),
        "38 references missing core_lib/src/api.rs: {obs_files:?}"
    );

    let obs_ext = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "ext_dep::ExternalMarker",
                "steps": [{ "step": "follow_trail", "kind": "references" }],
                "detail": "debug"
            }),
        )
        .await;
    assert_eq!(obs_ext["steps"][0]["scale"], "external_symbol");
    assert_eq!(obs_ext["steps"][1]["kind"], "references");
    assert_eq!(obs_ext["focal_node"]["node_kind"], "external_symbol");
}

async fn verify_39_who_uses_summary(env: &CanonicalEnv) {
    let obs = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "core_lib::model::SharedToken",
                "steps": [{
                    "step": "follow_trail",
                    "kind": "references",
                    "group_by_module": true
                }],
                "detail": "debug"
            }),
        )
        .await;
    let obs_rows: Vec<(String, u64)> = obs["trail"]
        .as_array()
        .expect("obs grouped references trail")
        .iter()
        .map(|s| {
            (
                s["qualified_name"].as_str().unwrap().to_string(),
                s["usage_summary"]["total_count"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert!(!obs_rows.is_empty());
    assert!(obs_rows.windows(2).all(|w| w[0].1 >= w[1].1));
    assert!(
        obs_rows.iter().any(|(m, c)| m == "core_lib::api" && *c > 0),
        "39 grouped references missing core_lib::api: {obs_rows:?}"
    );

    let obs_ext = env
        .observe(
            "follow_trail",
            json!({
                "qualified_name": "ext_dep::ExternalMarker",
                "steps": [{
                    "step": "follow_trail",
                    "kind": "references",
                    "group_by_module": true
                }],
                "detail": "debug"
            }),
        )
        .await;
    assert_eq!(obs_ext["steps"][0]["scale"], "external_symbol");
    assert_eq!(obs_ext["steps"][1]["kind"], "references");
    assert_eq!(obs_ext["focal_node"]["node_kind"], "external_symbol");
}

async fn verify_40_workspace_stats(env: &CanonicalEnv) {
    let disc = env
        .discover("workspace_overview", json!({ "detail": "full" }))
        .await;
    let disc_stats = &disc["summary"]["workspace_overview"]["graph_stats_all_compilations"];
    assert!(
        disc_stats["nodes"]["item"].as_u64().unwrap_or(0) > 0,
        "40 workspace_overview full graph_stats missing item nodes: {disc_stats:#}"
    );
    assert!(
        // Envelope v2 (on-point slice 6a): snake keys (`crate_` leaked a Rust name, `01 I-5`).
        disc_stats["nodes"]["crate"].as_u64().unwrap_or(0) > 0,
        "40 workspace_overview full graph_stats missing crate nodes: {disc_stats:#}"
    );
    assert!(
        disc_stats["bindings_by_kind"]["declared"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "40 workspace_overview full graph_stats missing Declared bindings: {disc_stats:#}"
    );
    assert!(
        disc_stats["visibility"]["pub"].as_u64().unwrap_or(0) > 0,
        "40 workspace_overview full graph_stats missing pub visibility count: {disc_stats:#}"
    );
    assert!(
        disc_stats["items_by_kind"]["function"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "40 workspace_overview full graph_stats missing Function count: {disc_stats:#}"
    );
}

#[tokio::test]
async fn all_40_canonical_capabilities_succeed_after_legacy_retirement() {
    let env = CanonicalEnv::setup().await;

    verify_mcp_surface_and_codemap(&env).await;
    verify_01_call_graph(&env).await;
    verify_02_callers_in_crate(&env).await;
    verify_03_calls_from(&env).await;
    verify_04_channel_capacity_audit(&env).await;
    verify_05_crate_dependency_metric(&env).await;
    verify_06_crate_edges(&env).await;
    verify_07_crate_types(&env).await;
    verify_08_dead_pub_in_crate(&env).await;
    verify_09_dead_pub_report(&env).await;
    verify_10_derive_audit(&env).await;
    verify_11_enum_variants(&env).await;
    verify_12_fn_body_audit(&env).await;
    verify_13_forbidden_dependency_check(&env).await;
    verify_14_function_signature(&env).await;
    verify_15_functions_with_filter(&env).await;
    verify_16_get_declared_reexports(&env).await;
    verify_17_get_exports(&env).await;
    verify_18_get_imports(&env).await;
    verify_19_get_reexports(&env).await;
    verify_20_get_similar_code(&env).await;
    verify_21_item_attributes(&env).await;
    verify_22_items_with_attribute(&env).await;
    verify_23_missing_docs_audit(&env).await;
    verify_24_module_dependencies(&env).await;
    verify_25_module_tree(&env).await;
    verify_26_mut_static_audit(&env).await;
    verify_27_overlaps(&env).await;
    verify_28_pub_use_pub_type_audit(&env).await;
    verify_29_re_export_chain(&env).await;
    verify_30_recursion_check(&env).await;
    verify_31_recursive_callers_count(&env).await;
    verify_32_search(&env).await;
    verify_33_semantic_overlaps(&env).await;
    verify_34_similar_to_item(&env).await;
    verify_35_unsafe_audit(&env).await;
    verify_36_who_calls(&env).await;
    verify_37_who_imports(&env).await;
    verify_38_who_uses(&env).await;
    verify_39_who_uses_summary(&env).await;
    verify_40_workspace_stats(&env).await;
}
