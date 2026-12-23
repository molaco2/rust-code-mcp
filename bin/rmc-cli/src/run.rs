//! Top-level execution coordinator, REPL loop, and exit codes for `rmc`.

use std::env;
use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser};
use serde_json::Value;

use crate::cli::{Cli, CompletionCmd, GlobalOpts, ToolCmd};
use crate::complete::{complete_refs, generate_zsh};
use crate::config::{ConfigError, ResolvedConfig, anchor, load_and_resolve};
use crate::policy::{MutationPolicy, WriteToolRefused, is_write_capable_tool};
use crate::record::{build_record, write_record};
use crate::render::{OutputMode, RenderOpts, Rendered, render_outcome, render_preview};
use crate::repl::{ReplAction, ReplError, parse_line};
use crate::request::{BuildCtx, RequestError, ToolRequest, build_request};
use crate::session::{ServerLaunch, ServerSession, SessionError, resolve_server};
use crate::state::{SessionState, StateStore, extract_outcome, now_epoch_secs};

/// Process exit codes shared across all `rmc` commands.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Ok,
    ToolError,
    Usage,
    Failure,
}

impl Exit {
    /// Converts the exit status into its numeric process exit code.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::ToolError => 1,
            Self::Usage => 2,
            Self::Failure => 3,
        }
    }
}

/// Injectable standard streams for deterministic testing.
pub(crate) struct Console<'io> {
    pub(crate) input: &'io mut dyn BufRead,
    pub(crate) out: &'io mut dyn Write,
    pub(crate) err: &'io mut dyn Write,
    pub(crate) is_tty: bool,
}

/// Shared execution settings for one CLI invocation or REPL session.
pub(crate) struct CallContext {
    pub(crate) cfg: ResolvedConfig,
    pub(crate) policy: MutationPolicy,
    pub(crate) render: RenderOpts,
    pub(crate) cwd: PathBuf,
    pub(crate) artifact_id: String,
    pub(crate) state: SessionState,
    pub(crate) store: Option<StateStore>,
    pub(crate) is_repl: bool,
    pub(crate) save_seq: usize,
    pub(crate) last_record: Option<Value>,
}

impl CallContext {
    fn build_ctx(&self, now_secs: u64) -> BuildCtx<'_> {
        BuildCtx {
            cfg: &self.cfg,
            state: &self.state,
            artifact_id: &self.artifact_id,
            cwd: &self.cwd,
            now_secs,
        }
    }
}

/// Top-level command execution error mapped onto [`Exit`].
#[must_use]
#[derive(Debug, thiserror::Error)]
pub(crate) enum RunError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Policy(#[from] WriteToolRefused),
    #[error(transparent)]
    Request(#[from] RequestError),
    #[error(transparent)]
    Repl(#[from] ReplError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("i/o error: {0}")]
    Io(#[from] io::Error),
}

impl RunError {
    pub(crate) const fn exit(&self) -> Exit {
        match self {
            Self::Config(_) | Self::Policy(_) | Self::Request(_) | Self::Repl(_) => Exit::Usage,
            Self::Session(_) | Self::Io(_) => Exit::Failure,
        }
    }
}

/// Runs `rmc` against the current process streams and working directory.
pub fn run(args: impl IntoIterator<Item = OsString>) -> Exit {
    let cwd = env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let (mut out, mut err) = (io::stdout(), io::stderr());
    let mut input = io::BufReader::new(io::stdin());
    let is_tty = out.is_terminal();
    let mut console = Console {
        input: &mut input,
        out: &mut out,
        err: &mut err,
        is_tty,
    };
    run_with(args, &cwd, &|key| env::var(key).ok(), &mut console)
}

/// Runs `rmc` with injected working directory, env reader, and streams.
pub(crate) fn run_with(
    args: impl IntoIterator<Item = OsString>,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    console: &mut Console<'_>,
) -> Exit {
    let cli = match Cli::try_parse_from(args) {
        Ok(parsed) => parsed,
        Err(err) => return handle_clap_error(err, console),
    };
    let Some(command) = cli.command else {
        return emit_text(Cli::command().render_help().to_string(), console);
    };
    match run_parsed(&cli.global, &command, cwd, env, console) {
        Ok(exit) => exit,
        Err(err) => report(show(Err(err), console), console),
    }
}

fn run_parsed(
    global: &GlobalOpts,
    command: &ToolCmd,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    console: &mut Console<'_>,
) -> Result<Exit, RunError> {
    let cfg = load_and_resolve(global, cwd, env)?;
    let mut ctx = init_context(cfg, global, command, cwd, env, console.is_tty);
    if ctx.render.verbose {
        emit_provenance(&ctx.cfg, console.err);
    }
    if let ToolCmd::Completion { kind } = command {
        let text = match kind {
            CompletionCmd::Zsh => generate_zsh(),
            CompletionCmd::Refs => complete_refs(&ctx.state),
        };
        return Ok(emit_text(text, console));
    }
    let prebuilt = if ctx.is_repl {
        None
    } else {
        let req = build_request(command, &ctx.build_ctx(now_epoch_secs()), ctx.policy)?;
        if ctx.render.mode == OutputMode::DryRun {
            return Ok(report(
                show(Ok((render_preview(&req, &ctx.render), Exit::Ok)), console),
                console,
            ));
        }
        Some(req)
    };
    let launch = launch_for(&ctx.cfg)?;
    let mut session = ServerSession::spawn(&launch)?;
    let exit = match prebuilt {
        Some(req) => report(
            show(execute_built(req, &mut session, &mut ctx), console),
            console,
        ),
        None => repl_loop(&mut session, &mut ctx, console),
    };
    Ok(finish(session, exit, console))
}

fn init_context(
    cfg: ResolvedConfig,
    global: &GlobalOpts,
    command: &ToolCmd,
    cwd: &Path,
    env: &dyn Fn(&str) -> Option<String>,
    is_tty: bool,
) -> CallContext {
    let artifact_id = cfg
        .artifact_root
        .as_deref()
        .map_or_else(|| "default".into(), |p| p.to_string_lossy().into_owned());
    let store = (!cfg.no_state)
        .then(|| {
            StateStore::open(&cfg.workspace, &artifact_id, global.session.as_deref(), env).ok()
        })
        .flatten();
    let state = store
        .as_ref()
        .and_then(|s| s.load(&cfg.workspace, &artifact_id).ok())
        .unwrap_or_else(|| SessionState::new(&cfg.workspace, &artifact_id));
    CallContext {
        cfg,
        policy: if global.allow_mutations {
            MutationPolicy::AllowMutations
        } else {
            MutationPolicy::ReadOnly
        },
        render: render_opts(global, is_tty, env),
        cwd: cwd.to_path_buf(),
        artifact_id,
        state,
        store,
        is_repl: matches!(command, ToolCmd::Repl),
        save_seq: 0,
        last_record: None,
    }
}

pub(crate) fn launch_for(cfg: &ResolvedConfig) -> Result<ServerLaunch, SessionError> {
    let exe = env::current_exe().ok();
    let server = resolve_server(cfg.server.as_deref(), exe.as_deref())?;
    Ok(ServerLaunch {
        server,
        workspace: cfg.workspace.clone(),
        artifact_root: cfg.artifact_root.clone(),
        timeout: cfg.timeout,
    })
}

fn execute_built(
    req: ToolRequest,
    session: &mut ServerSession,
    ctx: &mut CallContext,
) -> Result<(Rendered, Exit), RunError> {
    let now = now_epoch_secs();
    let tool_meta = session.tool(&req.tool);
    ctx.policy.check(&req.tool, tool_meta)?;
    let is_write = is_write_capable_tool(&req.tool, tool_meta);
    if ctx.render.mode == OutputMode::DryRun {
        return Ok((render_preview(&req, &ctx.render), Exit::Ok));
    }
    let outcome = session.call(&req.tool, req.arguments.clone())?;
    let persist_q = ctx.is_repl || ctx.cfg.persist_queries;
    let ext = extract_outcome(
        &req.tool,
        &req.arguments,
        &outcome.raw,
        &ctx.cfg.workspace,
        persist_q,
    );
    let record = build_record(
        &req.tool,
        &req.arguments,
        &outcome.raw,
        outcome.elapsed,
        outcome.is_error,
    );
    if let Some(dir) = ctx.cfg.save.as_deref() {
        ctx.save_seq += 1;
        let path = dir.join(format!("{:03}-{}.json", ctx.save_seq, req.tool));
        write_record(&path, &record)?;
    }
    ctx.last_record = Some(record);
    if !outcome.is_error && !is_write {
        if let Some(target) = req.selected_target.as_ref() {
            ctx.state.last_target = Some(target.clone());
        }
        ctx.state.record_call(&req.tool, &ext, now);
        if let Some(store) = ctx.store.as_ref() {
            let _ = store.save(&ctx.state.for_disk(ctx.cfg.persist_queries));
        }
    }
    let rendered = render_outcome(&req.tool, &outcome.raw, &ext, outcome.elapsed, &ctx.render);
    Ok((
        rendered,
        if outcome.is_error {
            Exit::ToolError
        } else {
            Exit::Ok
        },
    ))
}

pub(crate) fn repl_loop(
    session: &mut ServerSession,
    ctx: &mut CallContext,
    console: &mut Console<'_>,
) -> Exit {
    let mut buf = String::new();
    loop {
        buf.clear();
        if console.is_tty {
            let _ = write!(console.err, "rmc> ");
            let _ = console.err.flush();
        }
        match console.input.read_line(&mut buf) {
            Ok(0) => return Exit::Ok,
            Ok(_) => {}
            Err(err) => {
                let _ = writeln!(console.err, "error: repl input failed: {err}");
                return Exit::Failure;
            }
        }
        match parse_line(&buf) {
            Ok(ReplAction::Empty) => {}
            Ok(ReplAction::Quit) => return Exit::Ok,
            Ok(action) => {
                if handle_repl_action(action, session, ctx, console) == Exit::Failure {
                    return Exit::Failure;
                }
            }
            Err(err) => {
                let _ = writeln!(console.err, "error: {err}");
            }
        }
    }
}

fn handle_repl_action(
    action: ReplAction,
    session: &mut ServerSession,
    ctx: &mut CallContext,
    console: &mut Console<'_>,
) -> Exit {
    match action {
        ReplAction::Help(_) => emit_text(Cli::command().render_help().to_string(), console),
        ReplAction::Tools => {
            let names: Vec<&str> = session.tools().iter().map(|t| t.name.as_ref()).collect();
            emit_text(format!("{}\n", names.join("\n")), console)
        }
        ReplAction::Last => {
            let body = ctx
                .last_record
                .as_ref()
                .and_then(|v| serde_json::to_string_pretty(v).ok())
                .map_or_else(|| "no previous call\n".into(), |s| format!("{s}\n"));
            emit_text(body, console)
        }
        ReplAction::Save(path) => {
            if let Some(rec) = ctx.last_record.as_ref()
                && let Err(err) = write_record(&anchor(&ctx.cwd, &path), rec)
            {
                let _ = writeln!(console.err, "error: save failed: {err}");
            }
            Exit::Ok
        }
        ReplAction::Run(words) => {
            let mut argv = vec![OsString::from("rmc")];
            argv.extend(words.into_iter().map(OsString::from));
            match Cli::try_parse_from(argv) {
                Ok(Cli {
                    command: Some(cmd), ..
                }) => {
                    let res = build_request(&cmd, &ctx.build_ctx(now_epoch_secs()), ctx.policy)
                        .map_err(RunError::from)
                        .and_then(|req| execute_built(req, session, ctx));
                    report(show(res, console), console)
                }
                Ok(_) => Exit::Ok,
                Err(err) => handle_clap_error(err, console),
            }
        }
        ReplAction::Empty | ReplAction::Quit => Exit::Ok,
    }
}

pub(crate) fn finish(session: ServerSession, exit: Exit, console: &mut Console<'_>) -> Exit {
    if let Err(err) = session.close() {
        let _ = writeln!(console.err, "error: {err}");
        return if exit == Exit::Ok {
            Exit::Failure
        } else {
            exit
        };
    }
    exit
}

fn render_opts(
    global: &GlobalOpts,
    is_tty: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> RenderOpts {
    let mode = match (global.dry_run, global.raw, global.plain) {
        (true, _, _) => OutputMode::DryRun,
        (_, true, _) => OutputMode::Raw,
        (_, _, true) => OutputMode::Plain,
        _ => OutputMode::Content,
    };
    let no_color = global.no_color || env("NO_COLOR").is_some_and(|v| !v.is_empty());
    RenderOpts {
        mode,
        is_tty,
        quiet: global.quiet,
        verbose: global.verbose,
        color: is_tty && !no_color && mode == OutputMode::Content,
    }
}

fn emit_provenance(cfg: &ResolvedConfig, err: &mut dyn Write) {
    let _ = writeln!(err, "workspace: {}", cfg.workspace.display());
    if let Some(art) = cfg.artifact_root.as_deref() {
        let src = cfg.artifact_source.label();
        let _ = writeln!(err, "artifact_root: {} ({src})", art.display());
    }
    let prof = cfg.profile.as_deref().unwrap_or("<server default>");
    let _ = writeln!(err, "profile: {prof} ({})", cfg.profile_source.label());
}

fn emit_text(stdout: String, console: &mut Console<'_>) -> Exit {
    let r = Rendered {
        stdout,
        stderr: String::new(),
    };
    report(show(Ok((r, Exit::Ok)), console), console)
}

fn handle_clap_error(err: clap::Error, console: &mut Console<'_>) -> Exit {
    let msg = err.to_string();
    let (stdout, stderr, exit) = if err.exit_code() == 0 {
        (msg, String::new(), Exit::Ok)
    } else {
        (String::new(), msg, Exit::Usage)
    };
    report(
        show(Ok((Rendered { stdout, stderr }, exit)), console),
        console,
    )
}

pub(crate) fn show(
    result: Result<(Rendered, Exit), RunError>,
    console: &mut Console<'_>,
) -> io::Result<Exit> {
    match result {
        Ok((rendered, exit)) => {
            console.out.write_all(rendered.stdout.as_bytes())?;
            console.out.flush()?;
            if !rendered.stderr.is_empty() {
                console.err.write_all(rendered.stderr.as_bytes())?;
                console.err.flush()?;
            }
            Ok(exit)
        }
        Err(err) => {
            writeln!(console.err, "error: {err}")?;
            console.err.flush()?;
            Ok(err.exit())
        }
    }
}

pub(crate) fn report(outcome: io::Result<Exit>, console: &mut Console<'_>) -> Exit {
    match outcome {
        Ok(exit) => exit,
        Err(err) => {
            let _ = writeln!(console.err, "error: output write failed: {err}");
            Exit::Failure
        }
    }
}

#[cfg(test)]
#[path = "../tests/run-tests.rs"]
mod tests;
