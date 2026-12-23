use std::path::Path;
use std::time::Duration;

use clap::Parser;
use serde_json::json;

use super::{OutputMode, RenderOpts, render_content, render_outcome, render_preview};
use crate::cli::Cli;
use crate::config::load_and_resolve;
use crate::policy::MutationPolicy;
use crate::request::{BuildCtx, build_request};
use crate::state::{Extracted, SessionState};

fn make_opts(mode: OutputMode, quiet: bool) -> RenderOpts {
    RenderOpts {
        mode,
        is_tty: false,
        quiet,
        verbose: false,
        color: false,
    }
}

#[test]
fn preview_prints_request_json_and_derived_footer() {
    let cli = Cli::try_parse_from(["rmc", "discover", "lookup", "spawn", "--dry-run"]).unwrap();
    let cfg = load_and_resolve(&cli.global, Path::new("."), &|_| None).unwrap();
    let st = SessionState::new(&cfg.workspace, "default");
    let bctx = BuildCtx {
        cfg: &cfg,
        state: &st,
        artifact_id: "default",
        cwd: Path::new("."),
        now_secs: 100,
    };
    let req = build_request(&cli.command.unwrap(), &bctx, MutationPolicy::ReadOnly).unwrap();
    let r = render_preview(&req, &make_opts(OutputMode::DryRun, false));
    assert!(r.stdout.contains("\"tool\": \"discover\""));
    assert!(r.stderr.contains("dry run") && r.stderr.contains("/request/params/fuzzy"));
}

#[test]
fn render_outcome_supports_raw_pipe_plain_and_quiet() {
    let payload =
        json!({"content":[{"type":"text","text":"hello"},{"type":"text","text":"world"}]});
    assert_eq!(render_content(&payload), "hello\nworld\n");
    let (ext, ms) = (Extracted::default(), Duration::from_millis(7));
    let piped = render_outcome(
        "workspace",
        &payload,
        &ext,
        ms,
        &make_opts(OutputMode::Content, false),
    );
    assert_eq!(piped.stdout, "hello\nworld\n");
    assert!(piped.stderr.contains("-- workspace · 7ms"));
    let raw = render_outcome(
        "workspace",
        &payload,
        &ext,
        ms,
        &make_opts(OutputMode::Raw, true),
    );
    assert!(raw.stdout.contains("\"content\"") && raw.stderr.is_empty());
}
