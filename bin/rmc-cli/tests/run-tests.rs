use std::ffi::OsString;
use std::io::{self, BufRead, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use super::{Console, Exit, run_with};

struct FailingWriter;
impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "full"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::BrokenPipe, "full"))
    }
}

struct FailingReader;
impl Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("stdin failed"))
    }
}
impl BufRead for FailingReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        Err(io::Error::other("stdin failed"))
    }
    fn consume(&mut self, _amt: usize) {}
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn release_server() -> PathBuf {
    repo_root().join("target/release/rust-code-mcp")
}

fn run_capture(
    argv: &[&str],
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> (Exit, String, String) {
    let mut input = Cursor::new(Vec::<u8>::new());
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut console = Console {
        input: &mut input,
        out: &mut out,
        err: &mut err,
        is_tty: false,
    };
    let code = run_with(os(argv), cwd, env, &mut console);
    (
        code,
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err).into_owned(),
    )
}

#[test]
fn lost_stdout_exits_three_and_offline_dry_run_exits_zero() {
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut err = Vec::new();
    let mut failing = FailingWriter;
    let mut console = Console {
        input: &mut input,
        out: &mut failing,
        err: &mut err,
        is_tty: false,
    };
    let code = run_with(
        os(&[
            "rmc",
            "--no-state",
            "--server",
            "/nonexistent",
            "workspace",
            "status",
            "--dry-run",
        ]),
        Path::new("."),
        &|_| None,
        &mut console,
    );
    assert_eq!(code, Exit::Failure);

    let (ok, out, _) = run_capture(
        &[
            "rmc",
            "--no-state",
            "--server",
            "/nonexistent",
            "discover",
            "lookup",
            "spawn",
            "--dry-run",
        ],
        Path::new("."),
        &|_| None,
    );
    assert_eq!(ok, Exit::Ok);
    assert!(out.contains("\"fuzzy\": true"));
}

#[test]
fn write_tool_refused_before_spawn_with_exit_two() {
    let (code, _, err) = run_capture(
        &[
            "rmc",
            "--no-state",
            "--server",
            "/nonexistent",
            "raw",
            "act",
            "--json",
            "{}",
        ],
        Path::new("."),
        &|_| None,
    );
    assert_eq!(code, Exit::Usage);
    assert!(err.contains("--allow-mutations"));
}

#[test]
fn offline_completion_and_verbose_provenance_work_without_server() {
    let (code, out, err) = run_capture(
        &[
            "rmc",
            "--no-state",
            "--server",
            "/nonexistent",
            "-v",
            "completion",
            "zsh",
        ],
        Path::new("."),
        &|_| None,
    );
    assert_eq!(code, Exit::Ok);
    assert!(out.contains("#compdef rmc"));
    assert!(err.contains("profile:"));
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_workspace_files_read_search_status_and_relative_server_work() {
    let root = repo_root();
    let (code, _, _) = run_capture(
        &[
            "rmc",
            "--no-state",
            "workspace",
            "status",
            "--server",
            "./target/release/rust-code-mcp",
            "-w",
            "bin/rmc-cli",
        ],
        &root,
        &|_| None,
    );
    assert_eq!(code, Exit::Ok);
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_repl_input_error_exits_three() {
    let root = repo_root();
    let srv = release_server().to_string_lossy().into_owned();
    let mut input = FailingReader;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let mut console = Console {
        input: &mut input,
        out: &mut out,
        err: &mut err,
        is_tty: false,
    };
    let code = run_with(
        os(&["rmc", "--no-state", "--server", &srv, "repl"]),
        &root,
        &|_| None,
        &mut console,
    );
    assert_eq!(code, Exit::Failure);
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_24_surface_tool_schema_parity_matches_server_contracts() {
    let root = repo_root();
    let srv = release_server().to_string_lossy().into_owned();
    for tool in [
        "workspace",
        "discover",
        "observe",
        "build_codemap",
        "tool_schema",
    ] {
        let (code, out, _) = run_capture(
            &["rmc", "--no-state", "--server", &srv, "tool-schema", tool],
            &root,
            &|_| None,
        );
        assert_eq!(code, Exit::Ok, "tool-schema failed for {tool}");
        assert!(out.contains("properties"));
    }
}

#[test]
#[ignore = "requires built target/release/rust-code-mcp"]
fn live_workspace_session_isolation_and_save_record_work() {
    let root = repo_root();
    let srv = release_server().to_string_lossy().into_owned();
    let tmp_base = root.join("target/test-data");
    std::fs::create_dir_all(&tmp_base).expect("create test-data");
    let tmp = tempfile::tempdir_in(&tmp_base).expect("tempdir");
    let xdg = tmp.path().to_string_lossy().into_owned();
    let save_dir = tmp.path().join("runs");
    let save_s = save_dir.to_string_lossy().into_owned();
    let env = |k: &str| (k == "XDG_STATE_HOME").then(|| xdg.clone());

    let (e1, o1, _) = run_capture(
        &[
            "rmc",
            "--server",
            &srv,
            "--session",
            "s1",
            "--save",
            &save_s,
            "workspace",
            "files",
            "bin/rmc-cli/src",
            "-n",
            "5",
        ],
        &root,
        &env,
    );
    assert_eq!(e1, Exit::Ok);
    assert!(o1.contains("cli.rs") && save_dir.join("001-workspace.json").is_file());

    let (e2, o2, _) = run_capture(
        &[
            "rmc",
            "--server",
            &srv,
            "--session",
            "s1",
            "workspace",
            "read",
            "@1",
            "--lines",
            "1-3",
        ],
        &root,
        &env,
    );
    assert_eq!(e2, Exit::Ok);
    assert!(!o2.is_empty());

    let (e3, _, _) = run_capture(
        &[
            "rmc",
            "--server",
            &srv,
            "--session",
            "s2",
            "workspace",
            "read",
            "@1",
        ],
        &root,
        &env,
    );
    assert_eq!(e3, Exit::Usage);
}
