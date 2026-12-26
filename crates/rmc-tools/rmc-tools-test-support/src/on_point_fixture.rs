//! The on-point fixture of `.docs/discover-observe-on-point-proposal.md` (section 6, step 3),
//! for the end-to-end defect tests of slice 0c part 2.
//!
//! - The fixture is the Frontend workspace `fixtures/on_point` of `rmc-graph-build-adapter`,
//!   read through the sibling path [`ON_POINT_FIXTURE`]. It is never built in place.
//! - [`OnPoint::build`] copies it into a fresh folder below this repository's `target/`
//!   (`target/on-point-e2e/<label>-<pid>-<nanos>/workspace`) and builds it with the production
//!   Cargo build (`BuildOptions::legacy_cargo`) into a runtime whose artifact root is the sibling
//!   folder `artifacts`. Nothing goes to the system temporary folder.
//! - **The harness cleans up after itself** ([`sweep_finished_copies`]). A test binary cannot run
//!   code after its last test, so the copies of a run stay until the next run of any harness
//!   binary: before its first copy, that run removes every copy whose process has ended. Each
//!   copy keeps its own path, because the per-build copy that a collapse point keeps depends on
//!   the path (slice 0c part 2, report section 7.1), and tests that read several copies need
//!   several paths. So `target/on-point-e2e/` holds the copies of the last run only.
//! - [`on_point`] is that build, made once per test binary and shared by its tests.
//! - [`MockEmbeddings`] is a deterministic OpenRouter-compatible embeddings server on loopback.
//!   With it, `similar_to` and `cluster` get vectors for the profile [`VOYAGE_PROFILE`] without a
//!   network call and without a paid call. [`mock_embedding`] says which items it makes similar.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

use rmc_graph_store::{OpenedSnapshot, WorkspaceGraphStore};
use rmc_runtime::project_paths::{
    EmbeddingBackend, ProjectPaths, resolve_embedding_backend_with_registry,
};
use rmc_runtime::readiness::{ReadinessEvidence, SessionEvidence, SessionSource};
use rmc_runtime::{
    ArtifactRoot, ProfileRegistry, RuntimeState, WorkspaceFs, WorkspaceLockGuard,
    parse_embedding_profiles_toml,
};
use serde_json::{Value, json};

/// The fixture, relative to the root of this repository.
pub const ON_POINT_FIXTURE: &str =
    "../rust-frontend/crates/rmc-graph/rmc-graph-build/rmc-graph-build-adapter/fixtures/on_point";

/// The embedding profile of every semantic call (`.docs/on-point-agent-rules.md`, rule 7).
pub const VOYAGE_PROFILE: &str = "openrouter-voyage-code-4";

/// The vector size of [`VOYAGE_PROFILE`].
pub const MOCK_EMBEDDING_DIM: usize = 1024;

const ON_POINT_PROFILES_TOML: &str = concat!(
    "[[profile]]\nname = \"openrouter-voyage-code-4\"\nruntime = \"openrouter\"\nmodel_id = \"voyageai/voyage-code-4\"\ntokenizer_model_id = \"voyageai/voyage-code-4\"\ndim = 1024\nmax_len = 32000\ndocument_input_type = \"document\"\nquery_input_type = \"query\"\noverlap_thresholds = { baseline_milli = 940, duplicate_milli = 970, family_milli = 955, similar_to_strong_milli = 930 }\n",
    "[[profile]]\nname = \"openrouter-qwen3-8b\"\nruntime = \"openrouter\"\nmodel_id = \"qwen/qwen3-embedding-8b\"\ntokenizer_model_id = \"Qwen/Qwen3-Embedding-8B\"\ndim = 4096\nmax_len = 32768\ndocument_input_type = \"search_document\"\nquery_input_type = \"search_query\"\n",
    "[[profile]]\nname = \"openrouter-text-embedding-3-large\"\nruntime = \"openrouter\"\nmodel_id = \"openai/text-embedding-3-large\"\ndim = 3072\nmax_len = 8191\ndocument_input_type = \"search_document\"\nquery_input_type = \"search_query\"\n",
);

/// Test registry defining shared remote test profiles (`openrouter-voyage-code-4`,
/// `openrouter-qwen3-8b`, and `openrouter-text-embedding-3-large`).
pub fn on_point_profile_registry() -> Arc<ProfileRegistry> {
    let reg = parse_embedding_profiles_toml(ON_POINT_PROFILES_TOML).expect("valid test profiles");
    Arc::new(reg)
}

/// Resolve one profile from [`on_point_profile_registry`] as an [`EmbeddingBackend`].
pub fn test_profile_backend(name: &str) -> EmbeddingBackend {
    let profile = on_point_profile_registry()
        .resolve(name)
        .expect("shared test profile");
    EmbeddingBackend::from_profile(profile)
}

/// The root of this repository.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("canonical repository root")
}

/// The fixture source directory in the Frontend repository.
pub fn fixture_source() -> PathBuf {
    let source = repo_root().join(ON_POINT_FIXTURE);
    source.canonicalize().unwrap_or_else(|error| {
        panic!(
            "the on-point fixture must exist at {}: {error}",
            source.display()
        )
    })
}

/// One built copy of the fixture and the runtime that owns its graph.
pub struct OnPoint {
    root: PathBuf,
    runtime: RuntimeState,
}

/// The shared copy of this test binary: copied and built on first use.
pub fn on_point() -> &'static OnPoint {
    static SHARED: OnceLock<OnPoint> = OnceLock::new();
    // The build runs on a plain thread, so a caller on a Tokio worker never nests runtimes.
    SHARED.get_or_init(|| off_runtime(|| OnPoint::build("shared")))
}

impl OnPoint {
    /// Copy the fixture into a fresh folder below `target/on-point-e2e/` and publish its graph.
    pub fn build(label: &str) -> Self {
        let fixture = Self::copy(label);
        fixture.publish();
        fixture
    }

    /// Copy the fixture into a fresh folder below `target/on-point-e2e/`, with no graph built
    /// (on-point slice 2: a workspace that was never prepared).
    pub fn copy(label: &str) -> Self {
        let base = fresh_folder(label);
        let root = base.join("workspace");
        copy_tree(&fixture_source(), &root);
        let root = root.canonicalize().expect("canonical fixture copy");
        let artifacts = base.join("artifacts");
        std::fs::create_dir_all(&artifacts).expect("create the artifact root");
        let artifact_root = ArtifactRoot::open(&artifacts).expect("open the artifact root");
        let runtime = RuntimeState::standalone_legacy_cargo(artifact_root)
            .expect("legacy-cargo runtime")
            .with_profile_registry(on_point_profile_registry());
        Self { root, runtime }
    }

    /// Build the current sources of the copy and publish the graph.
    pub fn publish(&self) {
        let store = self.graph_store();
        rmc_graph_build::build_and_persist(
            &store.workspace(),
            &store,
            rmc_graph_build::BuildOptions {
                force_rebuild: true,
                ..rmc_graph_build::BuildOptions::legacy_cargo()
            },
        )
        .expect("build and publish the on-point graph");
    }

    /// The canonical workspace root of the copy.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The workspace root as a request sends it.
    pub fn directory(&self) -> String {
        self.root.display().to_string()
    }

    /// The runtime whose artifact root holds the graph of this copy.
    pub fn runtime(&self) -> &RuntimeState {
        &self.runtime
    }

    /// Resolve an embedding profile against this fixture's [`ProfileRegistry`].
    pub fn resolve_backend(&self, profile: Option<&str>) -> Result<EmbeddingBackend, String> {
        resolve_embedding_backend_with_registry(self.runtime.profile_registry(), profile)
    }

    /// The admitted workspace of the copy.
    pub fn workspace(&self) -> WorkspaceFs {
        self.runtime
            .admit_workspace(&self.root)
            .expect("admit the fixture copy")
    }

    /// The graph store of the copy.
    pub fn graph_store(&self) -> WorkspaceGraphStore {
        self.runtime
            .workspace_graph_store(&self.workspace())
            .expect("graph store of the fixture copy")
    }

    /// The current published snapshot.
    pub fn snapshot(&self) -> OpenedSnapshot {
        rmc_graph_store::open_current(&self.graph_store())
            .expect("open the current snapshot")
            .expect("the fixture copy has a published snapshot")
    }

    /// A shared workspace guard, as `discover` holds one for its read. It is taken on a plain
    /// thread, so sync and async tests can both call this.
    pub fn guard(&self) -> WorkspaceLockGuard {
        let workspace = self.workspace();
        let registry = self.runtime.workspace_locks().clone();
        let root = self.root.clone();
        off_runtime(move || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("current-thread runtime")
                .block_on(registry.lock_shared_root(&workspace, &root))
        })
    }

    /// The readiness evidence of a clean session under `guard`, as `discover` observes it.
    pub fn evidence<'g>(
        &self,
        guard: &'g WorkspaceLockGuard,
        paths: &ProjectPaths,
    ) -> ReadinessEvidence<'g> {
        ReadinessEvidence::observe(
            &self.runtime,
            guard,
            SessionSource::Given(SessionEvidence::fresh()),
            Some(paths),
        )
        .expect("readiness evidence of the fixture copy")
    }

    /// Overwrite one file of the copy (a path relative to the workspace root).
    pub fn write(&self, relative: &str, contents: &str) {
        std::fs::write(self.root.join(relative), contents).expect("write a fixture file");
    }

    /// Read one file of the copy.
    pub fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.root.join(relative)).expect("read a fixture file")
    }
}

/// Run `work` on a plain thread and return its value.
pub fn off_runtime<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    thread::scope(|scope| {
        scope
            .spawn(work)
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// The marker file that names a folder of `target/on-point-e2e/` as a copy of this harness.
const COPY_MARKER: &str = ".on-point-harness-copy";

/// The folder that holds every fixture copy: `target/on-point-e2e/` of this repository.
pub fn copies_root() -> PathBuf {
    repo_root().join("target").join("on-point-e2e")
}

fn fresh_folder(label: &str) -> PathBuf {
    sweep_finished_copies();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    let folder = copies_root().join(format!("{label}-{}-{nanos}", std::process::id()));
    assert!(
        !folder.exists(),
        "a fresh fixture folder must not exist yet: {}",
        folder.display()
    );
    std::fs::create_dir_all(&folder).expect("create the fixture folder");
    std::fs::write(folder.join(COPY_MARKER), std::process::id().to_string())
        .expect("mark the fixture folder");
    folder
}

/// Remove, once per process, every fixture copy of a test run that has ended.
///
/// Only a folder that this harness created is removed: its name is `<label>-<pid>-<nanos>`, it
/// holds the copy `workspace/` and nothing but `workspace/`, `artifacts/` and the marker file,
/// and the process `<pid>` is not this one and is not running. A copy of a test binary that still
/// runs is kept. Without `/proc` no process can be checked, and nothing is removed. A folder that
/// another sweep removes first is skipped.
pub fn sweep_finished_copies() {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| {
        let Ok(entries) = std::fs::read_dir(copies_root()) else {
            return;
        };
        if !Path::new("/proc/self").exists() {
            return;
        }
        for entry in entries.flatten() {
            let path = entry.path();
            if is_finished_harness_copy(&path) {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    });
}

/// Whether `folder` is a copy that this harness made for a process that has ended.
fn is_finished_harness_copy(folder: &Path) -> bool {
    let Ok(kind) = std::fs::symlink_metadata(folder).map(|metadata| metadata.file_type()) else {
        return false;
    };
    if !kind.is_dir() {
        return false;
    }
    let Some(pid) = folder
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(copy_folder_pid)
    else {
        return false;
    };
    if pid == std::process::id() || Path::new("/proc").join(pid.to_string()).exists() {
        return false;
    }
    let Ok(children) = std::fs::read_dir(folder) else {
        return false;
    };
    let mut holds_workspace = false;
    for child in children.flatten() {
        match child.file_name().to_str() {
            Some("workspace") => holds_workspace = true,
            Some("artifacts" | COPY_MARKER) => {}
            _ => return false,
        }
    }
    holds_workspace
}

/// The process id in a copy folder name `<label>-<pid>-<nanos>`, or `None` for another name.
fn copy_folder_pid(name: &str) -> Option<u32> {
    let mut parts = name.rsplitn(3, '-');
    let nanos = parts.next()?;
    let pid = parts.next()?;
    let label = parts.next()?;
    let label_ok = !label.is_empty()
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    let nanos_ok = !nanos.is_empty() && nanos.bytes().all(|byte| byte.is_ascii_digit());
    (label_ok && nanos_ok).then(|| pid.parse().ok()).flatten()
}

fn copy_tree(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination).expect("create a fixture directory");
    for entry in std::fs::read_dir(source).expect("read a fixture directory") {
        let entry = entry.expect("fixture directory entry");
        let kind = entry.file_type().expect("fixture entry type");
        let target = destination.join(entry.file_name());
        assert!(
            !kind.is_symlink(),
            "the fixture holds no symlink: {}",
            entry.path().display()
        );
        if kind.is_dir() {
            assert_ne!(
                entry.file_name(),
                "target",
                "the fixture source holds a build directory"
            );
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).expect("copy a fixture file");
        }
    }
}

/// The JSON of a tool result: the text of its first content block, or the error of a refused
/// call as `{"error": {"code", "message", "data"}}`.
pub fn tool_json(result: Result<rmcp::model::CallToolResult, rmcp::ErrorData>) -> Value {
    match result {
        Ok(result) => {
            let text = crate::first_text(&result);
            serde_json::from_str(&text)
                .unwrap_or_else(|error| panic!("a tool result is JSON ({error}): {text}"))
        }
        Err(error) => json!({
            "error": {
                "code": error.code.0,
                "message": error.message,
                "data": error.data,
            }
        }),
    }
}

/// Like [`tool_json`], for finalized envelope-v2 `discover` / `observe` tool results: asserts the
/// real v2 envelope (`v == 2`, object `data`), then merges `data` fields alongside the hoisted
/// envelope slots (`status`, `focus`, `diagnostics`, `page`, `timings`) so tool-crate behavioral
/// tests inspect fields directly while still asserting v2 framing.
pub fn v2_flat_json(result: Result<rmcp::model::CallToolResult, rmcp::ErrorData>) -> Value {
    let blocks: Vec<String> = match &result {
        Ok(ok) => ok
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|t| t.text.clone()))
            .collect(),
        Err(_) => Vec::new(),
    };
    let mut value = tool_json(result);
    if value.get("error").is_some() {
        return value;
    }
    assert_eq!(
        value.get("v").and_then(Value::as_u64),
        Some(2),
        "expected finalized envelope v2: {value:#}"
    );
    let data = value
        .as_object_mut()
        .and_then(|object| object.remove("data"))
        .expect("envelope v2 must contain `data`");
    if let (Some(object), Value::Object(data_map)) = (value.as_object_mut(), data) {
        for (k, v) in data_map {
            object.insert(k, v);
        }
    }
    fn hydrate_text_blocks(node: &mut Value, blocks: &[String]) {
        match node {
            Value::Array(items) => {
                for item in items {
                    hydrate_text_blocks(item, blocks);
                }
            }
            Value::Object(map) => {
                if let Some(idx) = map.get("text_block").and_then(Value::as_u64)
                    && let Some(block) = blocks.get(idx as usize)
                {
                    let text = block
                        .split_once('\n')
                        .map_or(block.as_str(), |(_, body)| body);
                    map.insert("text".to_owned(), Value::String(text.to_owned()));
                }
                for child in map.values_mut() {
                    hydrate_text_blocks(child, blocks);
                }
            }
            _ => {}
        }
    }
    if blocks.len() > 1 {
        hydrate_text_blocks(&mut value, &blocks);
    }
    value
}

/// [`MockEmbeddings`] and the three environment variables that send every OpenRouter call to it,
/// with a dummy API key. Dropping it restores the variables, then stops the server, then releases
/// the process-wide OpenRouter environment lock.
pub struct MockOpenRouter {
    _env: [crate::EnvVarGuard; 3],
    server: MockEmbeddings,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl MockOpenRouter {
    pub fn start() -> Self {
        let lock = crate::lock_openrouter_env();
        let server = MockEmbeddings::start();
        let env = [
            crate::EnvVarGuard::set("RUST_CODE_MCP_OPENROUTER_BASE_URL", server.base_url()),
            crate::EnvVarGuard::set("OPENROUTER_API_KEY", "on-point-mock-key"),
            crate::EnvVarGuard::set("RUST_CODE_MCP_OPENROUTER_ENCODING_FORMAT", "float"),
        ];
        Self {
            _env: env,
            server,
            _lock: lock,
        }
    }

    /// The embedding requests the mock answered: what the real service would have billed.
    pub fn requests(&self) -> usize {
        self.server.requests()
    }
}

/// A deterministic OpenRouter-compatible embeddings server on loopback.
///
/// Point `RUST_CODE_MCP_OPENROUTER_BASE_URL` at [`MockEmbeddings::base_url`], and set
/// `OPENROUTER_API_KEY` to a dummy value, so that a call that the base URL failed to reach is
/// refused by the real service instead of paid.
pub struct MockEmbeddings {
    base_url: String,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    requests: Arc<std::sync::atomic::AtomicUsize>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockEmbeddings {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the mock embeddings server");
        let addr = listener.local_addr().expect("mock embeddings address");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(mut stream) = stream
                    && answer_embeddings_request(&mut stream)
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        Self {
            base_url: format!("http://{addr}/v1/embeddings"),
            addr,
            stop,
            requests,
            handle: Some(handle),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The embedding requests answered so far.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

impl Drop for MockEmbeddings {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Answer one request; `true` when it was an embeddings request with a body.
fn answer_embeddings_request(stream: &mut TcpStream) -> bool {
    let mut raw = Vec::new();
    let mut buffer = [0u8; 8192];
    let mut header_end = None;
    let mut content_length = 0usize;
    loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) | Err(_) => return false,
            Ok(read) => read,
        };
        raw.extend_from_slice(&buffer[..read]);
        if header_end.is_none()
            && let Some(position) = raw.windows(4).position(|window| window == b"\r\n\r\n")
        {
            header_end = Some(position + 4);
            let headers = String::from_utf8_lossy(&raw[..position + 4]);
            for line in headers.lines() {
                if let Some((name, value)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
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
        return false;
    };
    let request: Value =
        serde_json::from_slice(&raw[end..end + content_length]).unwrap_or_default();
    let inputs: Vec<String> = match request.get("input") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().unwrap_or_default().to_owned())
            .collect(),
        Some(Value::String(text)) => vec![text.clone()],
        _ => Vec::new(),
    };
    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(index, text)| json!({ "index": index, "embedding": mock_embedding(text) }))
        .collect();
    let body = json!({
        "data": data,
        "usage": { "prompt_tokens": inputs.len() * 4, "total_tokens": inputs.len() * 4 }
    })
    .to_string();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    true
}

/// The vector of one embedding input. The input starts with `qualified_name: <name>` and
/// `item_kind: <kind>` (`rmc-graph-similarity-embeddings/src/input.rs`); the family is read from
/// those two lines.
///
/// - The four `coord_tools::requests::Coord*::new` functions: one tight family (cosine 0.9975).
/// - The `#[test]` functions of `coord_tools::tests`: one tight family.
/// - `send_event` and `send_terminal_event` of `agent::turn::streaming`: one tight family.
/// - The structs `ShutdownAgentTool` and `SendMessageTool` of `coord_tools`: one tight family, so
///   that a struct cluster exists next to the unclustered request structs.
/// - The four `coord_tools::requests::Coord*` structs: one loose family, cosine 0.91. That is
///   below the 0.94 baseline of the Voyage profile, as the reviewed workspace measured (0.90 to
///   0.92, slice 0a answer 04-4).
/// - Every other input: its own near-orthogonal hash axes.
pub fn mock_embedding(text: &str) -> Vec<f32> {
    let mut lines = text.lines();
    let name = lines
        .next()
        .and_then(|line| line.strip_prefix("qualified_name: "))
        .unwrap_or(text);
    let kind = lines
        .next()
        .and_then(|line| line.strip_prefix("item_kind: "))
        .unwrap_or("");
    let hash = fnv1a(text);
    let is_struct = kind.eq_ignore_ascii_case("struct");
    let family = if name.contains("::requests::Coord") && name.ends_with("::new") {
        Some((0, 0.05))
    } else if name.contains("::requests::Coord") && is_struct {
        Some((1, 0.3145))
    } else if name.starts_with("coord_tools::tests::") {
        Some((2, 0.05))
    } else if name.ends_with("streaming::send_event")
        || name.ends_with("streaming::send_terminal_event")
    {
        Some((3, 0.05))
    } else if is_struct
        && (name.ends_with("::ShutdownAgentTool") || name.ends_with("::SendMessageTool"))
    {
        Some((4, 0.05))
    } else {
        None
    };
    let mut vector = vec![0.0f32; MOCK_EMBEDDING_DIM];
    let spread = MOCK_EMBEDDING_DIM - 64;
    match family {
        Some((axis, own)) => {
            vector[axis] = 1.0;
            vector[64 + (hash as usize % spread)] = own;
        }
        None => {
            vector[64 + (hash as usize % spread)] = 1.0;
            vector[64 + (hash.rotate_left(17) as usize % spread)] += 0.25;
        }
    }
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    for value in &mut vector {
        *value /= norm;
    }
    vector
}

fn fnv1a(text: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
#[path = "../tests/on_point_fixture_tests.rs"]
mod tests;
