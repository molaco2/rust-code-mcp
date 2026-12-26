// lancedb 0.29's async stack (lance_io::uring + moka::future) pushes the
// auto-trait Send check past the default 128-level recursion limit when
// the sync-manager future is spawned in main. Bump it locally; this is a
// compile-time inference budget, not a runtime cost.
#![recursion_limit = "512"]

use rmc_server::mcp::{
    ArtifactRoot, BACKGROUND_SYNC_ENABLED_VALUES, BACKGROUND_SYNC_ENV, BuildInputPolicy,
    DEFAULT_UNIT_INPUTS_DIR, EMBEDDING_PROFILES_ENV, ProfileRegistry, ServerRuntime, SyncManager,
    automatic_embedding_profile_name, cuda_capable_features_compiled, default_artifact_root,
    load_host_embedding_profiles, parse_background_sync_env, tune_process_allocator,
};
use rmc_server::tools::SearchTool;
use rmcp::{ServiceExt, transport::stdio};
use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tracing_subscriber::EnvFilter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: Called once at the very start of `main()` before constructing the
    // Tokio runtime or spawning any worker threads, satisfying glibc's
    // single-threaded `mallopt` startup requirement.
    unsafe {
        let _ = tune_process_allocator();
    }
    let args = match parse_args(std::env::args_os().skip(1))? {
        Invocation::Help => {
            println!("{USAGE}");
            return Ok(());
        }
        Invocation::Serve(args) => args,
    };
    // Fail closed if a legacy host still sets RMC_MODE (e.g. read_only /
    // development_token_required) so removed environment-based write
    // restrictions never fail open.
    reject_removed_rmc_mode_env(std::env::var_os(REMOVED_RMC_MODE_ENV).as_deref())?;
    let profile_registry =
        load_host_embedding_profiles(args.embedding_profiles.as_deref(), &|key| {
            std::env::var(key).ok()
        })?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve_mcp(args, Arc::new(profile_registry)))
}

async fn serve_mcp(
    args: ServerArgs,
    profile_registry: Arc<ProfileRegistry>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Default to WARN for everything, INFO for our own crate. Users who want
    // Keep dependency debug logs from overwhelming the MCP transport.
    //
    // Why this matters: RA emits millions of `tracing::debug!` events during
    // name resolution. With Level::DEBUG enabled globally, the formatter +
    // socket-stderr write pipeline becomes the bottleneck — `build_hypergraph`
    // on a multi-crate workspace went from ~7s to 7+ minutes purely from log
    // formatting overhead. Keep this at WARN unless explicitly overridden.
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("warn,rust_code_mcp=info,rmc_server=info,rmc_indexing=info")
    });
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    // M-050/H-010: default root is per binary identity so private/67-5 do not
    // share CURRENT. `--artifact-root` remains the host override. Migration:
    // hosts leaving a previously shared root must rebuild graph + BM25 once
    // under the new isolated path (or keep the old path via the override).
    // Build inputs are fixed by the host too (P11-D9): no tool request can change
    // them.
    let build_input_policy =
        BuildInputPolicy::from_host_env(args.unit_inputs.clone(), args.legacy_cargo)
            .map_err(|error| format!("{error}\n{USAGE}"))?;
    let artifact_path = resolve_artifact_root(args.artifact_root)?;
    tracing::info!(artifact_root = %artifact_path.display(), "Using artifact root");
    let artifact_root = ArtifactRoot::open(&artifact_path)?;

    tracing::info!("Starting MCP Server...");

    match &build_input_policy {
        BuildInputPolicy::LegacyCargo => tracing::warn!(
            "Legacy Cargo planner selected (--legacy-cargo / RMC_LEGACY_CARGO=1): graph builds, edit refreshes and session admission run cargo and rustc, and BM25 indexing, search readiness, background sync and the post-edit reindex read syntax editions with `cargo metadata`"
        ),
        BuildInputPolicy::UnitInputs(location) => {
            let default_directory = artifact_path.join(DEFAULT_UNIT_INPUTS_DIR);
            // The setup result prints a capture command that writes here; the capture needs the directory to exist.
            if location.is_none() {
                std::fs::create_dir_all(&default_directory)?;
            }
            tracing::info!(
                location = %location.clone().unwrap_or(default_directory).display(),
                "Explicit unit inputs (no Cargo or rustc runs in builds, edits, queries, search readiness, indexing or background sync; syntax editions come from the input set)"
            );
        }
        BuildInputPolicy::Fixed(_) => {}
    }
    let custom_profiles = profile_registry.has_custom_profiles();
    let runtime = ServerRuntime::with_sync_manager_and_policies(
        Arc::new(SyncManager::with_defaults(300)),
        build_input_policy,
        artifact_root,
    )?
    .with_profile_registry(profile_registry);
    tracing::info!(
        "Created MCP server runtime (5-minute sync interval; rust_edit_compiled={}; custom_embedding_profiles={}; env={})",
        cfg!(feature = "rust-edit"),
        custom_profiles,
        EMBEDDING_PROFILES_ENV
    );

    let background_sync_env = std::env::var(BACKGROUND_SYNC_ENV).ok();
    let background_sync_enabled = parse_background_sync_env(background_sync_env.as_deref());
    tracing::info!(
        "MCP startup defaults: background sync {} ({}='{}'; enabled only for {}, case-insensitive); automatic/background embedding profile default {}; CUDA-capable features compiled: {}",
        if background_sync_enabled {
            "enabled"
        } else {
            "disabled"
        },
        BACKGROUND_SYNC_ENV,
        background_sync_env.as_deref().unwrap_or("<unset>"),
        BACKGROUND_SYNC_ENABLED_VALUES,
        automatic_embedding_profile_name(),
        cuda_capable_features_compiled(),
    );

    if background_sync_enabled {
        runtime.start_background_sync();
        tracing::info!("Started background sync task");
    } else {
        tracing::info!(
            "Background sync task disabled; set {}=1 to enable",
            BACKGROUND_SYNC_ENV
        );
    }

    let service = match SearchTool::with_server_runtime(&runtime)
        .serve(stdio())
        .await
    {
        Ok(service) => service,
        Err(e) => {
            tracing::error!("serving error: {:?}", e);
            let shutdown = runtime.shutdown_gracefully(Duration::from_secs(10)).await;
            tracing::info!("Runtime shutdown after serve error: {:?}", shutdown);
            return Err(e.into());
        }
    };

    let service_result = service.waiting().await;
    if let Err(e) = &service_result {
        tracing::error!("service wait error: {:?}", e);
    }

    let shutdown = runtime.shutdown_gracefully(Duration::from_secs(10)).await;
    tracing::info!("Runtime shutdown complete: {:?}", shutdown);

    service_result?;
    Ok(())
}

const USAGE: &str = "usage: rust-code-mcp [--artifact-root PATH] [--unit-inputs PATH | --legacy-cargo] [--embedding-profiles PATH]
  --artifact-root PATH       per-server data root (default: per-binary data root)
  --unit-inputs PATH         captured unit inputs: a file, or a directory holding one <workspace-key>.json per
                             workspace (env RMC_UNIT_INPUTS; default <artifact-root>/unit-inputs/). An existing
                             directory is a directory; a missing path ending in .json (any case) is a file;
                             any other missing path is a directory. Symbolic links are refused.
  --legacy-cargo             plan with Cargo discovery (runs cargo and rustc; env RMC_LEGACY_CARGO=1)
  --embedding-profiles PATH  host custom embedding profiles TOML (env RMC_EMBEDDING_PROFILES; optional
                             default ~/.config/rust-code-mcp/embedding_profiles.toml; workspace files are
                             never read; symlinks and files > 256 KiB are refused)
  -h, --help                 print this text
--unit-inputs and --legacy-cargo are mutually exclusive on the command line, and likewise in the
environment. A flag wins over the environment variable of either mode. Write the inputs with
`rmc-input-capture --workspace <path> --output <file>`; the setup result of a missing file prints that command.";

#[derive(Debug, Default, PartialEq, Eq)]
struct ServerArgs {
    artifact_root: Option<PathBuf>,
    unit_inputs: Option<PathBuf>,
    legacy_cargo: bool,
    embedding_profiles: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum Invocation {
    Serve(ServerArgs),
    Help,
}

/// Parse the command line: `--flag VALUE` or `--flag=VALUE`; a repeated flag, an unknown argument and the
/// `--unit-inputs` / `--legacy-cargo` pair are usage errors.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Invocation, String> {
    let usage = |message: String| format!("{message}\n{USAGE}");
    let mut parsed = ServerArgs::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let text = arg
            .to_str()
            .ok_or_else(|| usage("arguments must be valid UTF-8".into()))?;
        let (flag, inline) = match text.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (text, None),
        };
        let mut value =
            |flag: &str| match inline.clone().map(OsString::from).or_else(|| args.next()) {
                Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
                _ => Err(usage(format!("{flag} requires a path"))),
            };
        match flag {
            "-h" | "--help" if inline.is_none() => return Ok(Invocation::Help),
            "--artifact-root" if parsed.artifact_root.is_none() => {
                parsed.artifact_root = Some(value(flag)?)
            }
            "--unit-inputs" if parsed.unit_inputs.is_none() => {
                parsed.unit_inputs = Some(value(flag)?)
            }
            "--legacy-cargo" if inline.is_none() && !parsed.legacy_cargo => {
                parsed.legacy_cargo = true
            }
            "--embedding-profiles" if parsed.embedding_profiles.is_none() => {
                parsed.embedding_profiles = Some(value(flag)?)
            }
            "--artifact-root" | "--unit-inputs" | "--legacy-cargo" | "--embedding-profiles" => {
                return Err(usage(format!(
                    "{flag} given more than once or with a bad value"
                )));
            }
            other => return Err(usage(format!("unexpected argument `{other}`"))),
        }
    }
    if parsed.unit_inputs.is_some() && parsed.legacy_cargo {
        return Err(usage(
            "--unit-inputs and --legacy-cargo are mutually exclusive".into(),
        ));
    }
    Ok(Invocation::Serve(parsed))
}

const REMOVED_RMC_MODE_ENV: &str = "RMC_MODE";

/// Fail closed when a legacy host still exports `RMC_MODE`.
///
/// Runtime mutation modes (`read_only`, `development_immediate`, `development_token_required`)
/// were removed in favor of compile-time capability selection: default `rust-code-mcp` builds
/// are strictly read-only without edit tools, while opt-in edit tools require building with
/// `--features rust-edit`. Refusing startup guarantees legacy read-only hosts never fail open.
fn reject_removed_rmc_mode_env(value: Option<&OsStr>) -> Result<(), String> {
    let Some(value) = value else {
        return Ok(());
    };
    let rendered = value.to_string_lossy();
    Err(format!(
        "{REMOVED_RMC_MODE_ENV} (`{rendered}`) has been removed and is no longer supported; \
         mutation authority is now selected at compile time (default builds are read-only with no edit tools; \
         build with `--features rust-edit` to enable edit tools). Unset {REMOVED_RMC_MODE_ENV} and select the desired binary build."
    ))
}

fn resolve_artifact_root(flag: Option<PathBuf>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let path = match flag {
        Some(path) => path,
        None => {
            let package = env!("CARGO_PKG_NAME");
            let build_identity =
                option_env!("RMC_SERVER_BUILD_ID").unwrap_or(env!("CARGO_MANIFEST_DIR"));
            default_artifact_root(package, build_identity)
        }
    };
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

#[cfg(test)]
#[path = "../tests/main_tests.rs"]
mod tests;
