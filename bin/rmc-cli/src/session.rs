//! Bounded stdio MCP session with dedicated OS stderr drain thread and 3-way
//! shutdown.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use std::{fmt, thread};

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, Tool};
use rmcp::service::{RoleClient, RunningService};
use rmcp::transport::TokioChildProcess;
use serde_json::Value;
use tokio::process::Command;
use tokio::runtime::{Builder, Runtime};

/// Timeout applied to handshake, tool listing, schema fetches, and shutdown.
pub(crate) const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum trailing stderr bytes retained from the child server process.
pub(crate) const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Launch parameters for spawning `rust-code-mcp` over stdio.
#[derive(Debug, Clone)]
pub(crate) struct ServerLaunch {
    pub(crate) server: PathBuf,
    pub(crate) workspace: PathBuf,
    pub(crate) artifact_root: Option<PathBuf>,
    pub(crate) timeout: Duration,
}

/// Result of one `tools/call` round trip.
#[derive(Debug, Clone)]
pub(crate) struct CallOutcome {
    pub(crate) raw: Value,
    pub(crate) is_error: bool,
    pub(crate) elapsed: Duration,
}

/// Lifecycle phase attached to transport failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Phase {
    #[error("spawn")]
    Spawn,
    #[error("initialize")]
    Initialize,
    #[error("list_tools")]
    ListTools,
    #[error("call")]
    Call,
    #[error("shutdown")]
    Shutdown,
}

/// Typed transport and lifecycle failures for [`ServerSession`].
#[must_use]
#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("server executable not found at '{0}'")]
    ServerNotFound(PathBuf),
    #[error("{phase} i/o error: {message}{}", data_suffix(stderr))]
    Io {
        phase: Phase,
        message: String,
        stderr: String,
    },
    #[error("{phase} timed out after {}s{}", timeout.as_secs(), data_suffix(stderr))]
    Timeout {
        phase: Phase,
        timeout: Duration,
        stderr: String,
    },
    #[error("{phase} protocol error: {message}{}", data_suffix(stderr))]
    Protocol {
        phase: Phase,
        message: String,
        stderr: String,
    },
}

/// Formats an optional stderr tail suffix for diagnostic messages.
pub(crate) fn data_suffix(stderr: &str) -> String {
    match stderr.trim() {
        "" => String::new(),
        trimmed => format!("\nserver stderr:\n{trimmed}"),
    }
}

/// Resolves the `rust-code-mcp` executable path from explicit flag or sibling
/// binary.
pub(crate) fn resolve_server(
    explicit: Option<&Path>,
    exe: Option<&Path>,
) -> Result<PathBuf, SessionError> {
    let path = explicit.map(Path::to_path_buf).unwrap_or_else(|| {
        exe.and_then(Path::parent).map_or_else(
            || PathBuf::from("rust-code-mcp"),
            |d| d.join("rust-code-mcp"),
        )
    });
    path.is_file()
        .then_some(path.clone())
        .ok_or(SessionError::ServerNotFound(path))
}

/// Live stdio MCP client session owning its runtime, service, and OS stderr
/// thread.
pub(crate) struct ServerSession {
    rt: Runtime,
    service: Option<RunningService<RoleClient, ()>>,
    stderr_thread: Option<thread::JoinHandle<Vec<u8>>>,
    tools: Vec<Tool>,
    timeout: Duration,
}

impl fmt::Debug for ServerSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerSession")
            .field("active", &self.service.is_some())
            .field("tools", &self.tools.len())
            .finish()
    }
}

impl ServerSession {
    /// Spawns `rust-code-mcp`, drains stderr on an OS thread, and lists tools.
    pub(crate) fn spawn(launch: &ServerLaunch) -> Result<Self, SessionError> {
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| io_err(Phase::Spawn, e, String::new()))?;
        let mut cmd = Command::new(&launch.server);
        cmd.current_dir(&launch.workspace);
        if let Some(root) = launch.artifact_root.as_deref() {
            cmd.arg("--artifact-root").arg(root);
        }
        let (transport, stderr_pipe) = rt
            .block_on(async {
                TokioChildProcess::builder(cmd)
                    .stderr(Stdio::piped())
                    .spawn()
            })
            .map_err(|e| io_err(Phase::Spawn, e, String::new()))?;
        let mut stderr_thread = spawn_stderr_drain(stderr_pipe);
        let mut service = wait_phase(
            &rt,
            Phase::Initialize,
            LIFECYCLE_TIMEOUT,
            async move { ().serve(transport).await },
            &mut stderr_thread,
        )?;
        let tools = match wait_phase(
            &rt,
            Phase::ListTools,
            LIFECYCLE_TIMEOUT,
            service.list_all_tools(),
            &mut stderr_thread,
        ) {
            Ok(t) => t,
            Err(err) => {
                let _ = rt.block_on(service.close_with_timeout(Duration::from_secs(2)));
                return Err(err);
            }
        };
        Ok(Self {
            rt,
            service: Some(service),
            stderr_thread,
            tools,
            timeout: launch.timeout,
        })
    }

    pub(crate) fn tools(&self) -> &[Tool] {
        &self.tools
    }

    pub(crate) fn tool(&self, name: &str) -> Option<&Tool> {
        self.tools.iter().find(|t| t.name.as_ref() == name)
    }

    /// Invokes one MCP tool with a bounded timeout.
    pub(crate) fn call(
        &mut self,
        tool: &str,
        arguments: Value,
    ) -> Result<CallOutcome, SessionError> {
        let Some(svc) = self.service.as_ref() else {
            return Err(io_err(Phase::Call, "session already closed", String::new()));
        };
        let mut params = CallToolRequestParams::new(tool.to_owned());
        if let Value::Object(map) = arguments {
            params = params.with_arguments(map);
        }
        let timeout = self.timeout;
        let started = Instant::now();
        let res = self
            .rt
            .block_on(async { tokio::time::timeout(timeout, svc.call_tool(params)).await });
        let elapsed = started.elapsed();
        match res {
            Ok(Ok(call_res)) => Ok(CallOutcome {
                is_error: call_res.is_error.unwrap_or(false),
                raw: serde_json::to_value(&call_res)
                    .map_err(|e| proto_err(Phase::Call, e, String::new()))?,
                elapsed,
            }),
            Ok(Err(e)) => Err(proto_err(Phase::Call, e, String::new())),
            Err(_) => Err(timeout_err(Phase::Call, timeout, String::new())),
        }
    }

    /// Performs bounded 3-way shutdown and joins stderr drain.
    pub(crate) fn close(mut self) -> Result<String, SessionError> {
        let Some(mut svc) = self.service.take() else {
            return Ok(join_stderr(&mut self.stderr_thread));
        };
        let res = self
            .rt
            .block_on(async move { svc.close_with_timeout(LIFECYCLE_TIMEOUT).await });
        let stderr = join_stderr(&mut self.stderr_thread);
        match res {
            Ok(Some(_)) => Ok(stderr),
            Ok(None) => Err(timeout_err(Phase::Shutdown, LIFECYCLE_TIMEOUT, stderr)),
            Err(e) => Err(io_err(Phase::Shutdown, e, stderr)),
        }
    }
}

impl Drop for ServerSession {
    fn drop(&mut self) {
        let _guard = self.rt.enter();
        let _ = self.service.take();
    }
}

fn wait_phase<T, E: fmt::Display>(
    rt: &Runtime,
    phase: Phase,
    timeout: Duration,
    fut: impl std::future::Future<Output = Result<T, E>>,
    stderr: &mut Option<thread::JoinHandle<Vec<u8>>>,
) -> Result<T, SessionError> {
    match rt.block_on(async { tokio::time::timeout(timeout, fut).await }) {
        Ok(Ok(val)) => Ok(val),
        Ok(Err(e)) => Err(proto_err(phase, e, join_stderr(stderr))),
        Err(_) => Err(timeout_err(phase, timeout, String::new())),
    }
}

fn timeout_err(phase: Phase, timeout: Duration, stderr: String) -> SessionError {
    SessionError::Timeout {
        phase,
        timeout,
        stderr,
    }
}

fn io_err(phase: Phase, msg: impl fmt::Display, stderr: String) -> SessionError {
    SessionError::Io {
        phase,
        message: msg.to_string(),
        stderr,
    }
}

fn proto_err(phase: Phase, msg: impl fmt::Display, stderr: String) -> SessionError {
    SessionError::Protocol {
        phase,
        message: msg.to_string(),
        stderr,
    }
}

#[cfg(unix)]
fn spawn_stderr_drain(
    stderr: Option<tokio::process::ChildStderr>,
) -> Option<thread::JoinHandle<Vec<u8>>> {
    let file = std::fs::File::from(stderr?.into_owned_fd().ok()?);
    Some(thread::spawn(move || read_bounded_tail(file)))
}

#[cfg(not(unix))]
fn spawn_stderr_drain(
    _stderr: Option<tokio::process::ChildStderr>,
) -> Option<thread::JoinHandle<Vec<u8>>> {
    None
}

fn read_bounded_tail(mut reader: impl Read) -> Vec<u8> {
    let (mut ring, mut chunk) = (Vec::new(), [0u8; 4096]);
    while let Ok(n) = reader.read(&mut chunk)
        && n > 0
    {
        ring.extend_from_slice(&chunk[..n]);
        if ring.len() > STDERR_TAIL_BYTES {
            ring.drain(..ring.len() - STDERR_TAIL_BYTES);
        }
    }
    ring
}

fn join_stderr(handle: &mut Option<thread::JoinHandle<Vec<u8>>>) -> String {
    handle.take().map_or_else(String::new, |h| {
        String::from_utf8_lossy(&h.join().unwrap_or_default()).into_owned()
    })
}

#[cfg(test)]
#[path = "../tests/session-tests.rs"]
mod tests;
