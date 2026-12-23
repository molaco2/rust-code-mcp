use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use super::{
    Phase, STDERR_TAIL_BYTES, ServerLaunch, ServerSession, SessionError, data_suffix,
    read_bounded_tail, resolve_server,
};

fn test_dir() -> TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-data");
    fs::create_dir_all(&base).expect("create target/test-data");
    tempfile::tempdir_in(&base).expect("tempdir")
}

fn release_server() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/rust-code-mcp")
}

use std::path::PathBuf;

#[test]
fn resolve_server_prefers_explicit_and_rejects_missing() {
    let tmp = test_dir();
    let fake = tmp.path().join("rust-code-mcp");
    fs::write(&fake, b"bin").expect("write");
    assert_eq!(resolve_server(Some(&fake), None).expect("explicit"), fake);
    let sibling_cli = tmp.path().join("rmc");
    assert_eq!(
        resolve_server(None, Some(&sibling_cli)).expect("sibling"),
        fake
    );
    assert!(matches!(
        resolve_server(Some(Path::new("/nonexistent/rust-code-mcp")), None),
        Err(SessionError::ServerNotFound(_))
    ));
}

#[test]
fn bounded_stderr_tail_caps_memory_and_formats_suffix() {
    let big = vec![b'a'; STDERR_TAIL_BYTES + 1024];
    let tail = read_bounded_tail(Cursor::new(big));
    assert_eq!(tail.len(), STDERR_TAIL_BYTES);
    assert!(data_suffix("   ").is_empty());
    assert!(data_suffix("boom").contains("server stderr:\nboom"));
    assert_eq!(Phase::Shutdown.to_string(), "shutdown");
}

#[tokio::test(flavor = "current_thread")]
async fn timeout_distinguishes_elapsed_from_inner_error() {
    let elapsed = tokio::time::timeout(
        Duration::from_millis(10),
        tokio::time::sleep(Duration::from_millis(80)),
    )
    .await;
    assert!(elapsed.is_err());
    let inner = tokio::time::timeout(Duration::from_secs(5), async {
        Err::<(), SessionError>(SessionError::Io {
            phase: Phase::Shutdown,
            message: "broken pipe".into(),
            stderr: String::new(),
        })
    })
    .await;
    assert!(matches!(
        inner,
        Ok(Err(SessionError::Io {
            phase: Phase::Shutdown,
            ..
        }))
    ));
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_session_spawns_lists_tools_calls_status_and_closes_cleanly() {
    let ws = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let launch = ServerLaunch {
        server: release_server(),
        workspace: ws.clone(),
        artifact_root: None,
        timeout: Duration::from_secs(60),
    };
    let mut session = ServerSession::spawn(&launch).expect("spawn");
    assert!(session.tool("workspace").is_some());
    assert!(session.tool("discover").is_some());
    assert!(session.tool("observe").is_some());
    let out = session
        .call(
            "workspace",
            json!({ "action": "status", "workspace": ws.to_string_lossy() }),
        )
        .expect("status call");
    assert!(!out.is_error);
    let _tail = session.close().expect("clean close");
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_session_fetches_tool_schema() {
    let ws = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let launch = ServerLaunch {
        server: release_server(),
        workspace: ws,
        artifact_root: None,
        timeout: Duration::from_secs(60),
    };
    let mut session = ServerSession::spawn(&launch).expect("spawn");
    let out = session
        .call("tool_schema", json!({ "name": "observe" }))
        .expect("tool_schema");
    assert!(!out.is_error);
    session.close().expect("clean close");
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_session_drains_stderr_on_os_thread_and_joins_on_close() {
    let ws = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let launch = ServerLaunch {
        server: release_server(),
        workspace: ws.clone(),
        artifact_root: None,
        timeout: Duration::from_secs(60),
    };
    let mut session = ServerSession::spawn(&launch).expect("spawn");
    let _ = session.call(
        "workspace",
        json!({ "action": "files", "workspace": ws.to_string_lossy(), "limit": 1 }),
    );
    let res = session.close();
    assert!(res.is_ok());
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_session_reports_missing_server_without_hang() {
    let launch = ServerLaunch {
        server: PathBuf::from("/nonexistent/rust-code-mcp"),
        workspace: PathBuf::from("."),
        artifact_root: None,
        timeout: Duration::from_secs(5),
    };
    let err = ServerSession::spawn(&launch).unwrap_err();
    assert!(matches!(
        err,
        SessionError::Io {
            phase: Phase::Spawn,
            ..
        }
    ));
}
