//! Typed MCP request builder translating `clap` + `serde` commands into JSON
//! payloads.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::cli::{
    BuildCodemapArgs, DiscoverArgs, DiscoverCmd, EmbeddingPolicy, JsonBypass, ObserveArgs,
    ObserveCmd, ScopeOpts, ToolCmd, WorkspaceArgs, WorkspaceCmd,
};
use crate::config::{ResolvedConfig, anchor};
use crate::policy::{MutationPolicy, WriteToolRefused};
use crate::state::{
    RefTarget, SessionState, StateError, continuation_request, plan_next, resolve_ref,
    target_to_fields,
};
use crate::target::{
    NavTarget, ReadRange, TargetError, normalize_crate_name, parse_bytes_flag, parse_lines_flag,
    parse_nav_target, parse_percent, parse_read_range, parse_rule, parse_trail_step,
};

/// Borrowed context for offline and stateful request construction.
pub(crate) struct BuildCtx<'a> {
    pub(crate) cfg: &'a ResolvedConfig,
    pub(crate) state: &'a SessionState,
    pub(crate) artifact_id: &'a str,
    pub(crate) cwd: &'a Path,
    pub(crate) now_secs: u64,
}

/// Validated MCP tool invocation ready for `--dry-run` or stdio transport.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolRequest {
    pub(crate) tool: String,
    pub(crate) arguments: Value,
    pub(crate) derived: Vec<String>,
    pub(crate) selected_target: Option<RefTarget>,
}

impl ToolRequest {
    fn new(
        tool: &str,
        arguments: Value,
        derived: Vec<String>,
        selected_target: Option<RefTarget>,
    ) -> Self {
        Self {
            tool: tool.to_owned(),
            arguments,
            derived,
            selected_target,
        }
    }

    fn plain(tool: &str, arguments: Value) -> Self {
        Self::new(tool, arguments, Vec::new(), None)
    }
}

/// Typed local validation and payload-construction errors.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub(crate) enum RequestError {
    #[error(transparent)]
    Target(#[from] TargetError),
    #[error(transparent)]
    Policy(#[from] WriteToolRefused),
    #[error(transparent)]
    State(#[from] StateError),
    #[error("failed to read JSON input '{path}': {source}")]
    InputIo { path: PathBuf, source: io::Error },
    #[error("invalid JSON payload: {0}")]
    InvalidJson(#[from] serde_json::Error),
    #[error("JSON payload must be a JSON object")]
    NotJsonObject,
    #[error("missing subcommand for '{0}' (pass a subcommand, --json, or --input)")]
    MissingSubcommand(&'static str),
    #[error("{0}")]
    InvalidUsage(&'static str),
}

/// Reads an exact JSON object from `--json` or `--input <PATH|->`.
pub(crate) fn read_json_input(
    bypass: &JsonBypass,
    cwd: &Path,
) -> Result<Option<Value>, RequestError> {
    let raw = if let Some(text) = bypass.json.as_deref() {
        text.to_owned()
    } else if let Some(path) = bypass.input.as_deref() {
        read_path_or_stdin(path, cwd)?
    } else {
        return Ok(None);
    };
    let val: Value = serde_json::from_str(&raw)?;
    val.is_object()
        .then_some(Some(val))
        .ok_or(RequestError::NotJsonObject)
}

fn read_path_or_stdin(path: &Path, cwd: &Path) -> Result<String, RequestError> {
    if path == Path::new("-") {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|source| RequestError::InputIo {
                path: path.to_path_buf(),
                source,
            })?;
        return Ok(buf);
    }
    let full = anchor(cwd, path);
    fs::read_to_string(&full).map_err(|source| RequestError::InputIo { path: full, source })
}

/// Builds a validated MCP [`ToolRequest`] from a parsed CLI command.
pub(crate) fn build_request(
    cmd: &ToolCmd,
    bctx: &BuildCtx<'_>,
    policy: MutationPolicy,
) -> Result<ToolRequest, RequestError> {
    match cmd {
        ToolCmd::Workspace(args) => build_workspace(args, bctx),
        ToolCmd::Discover(args) => build_discover(args, bctx),
        ToolCmd::Observe(args) => build_observe(args, bctx),
        ToolCmd::BuildCodemap(args) => build_codemap(args, bctx),
        ToolCmd::ToolSchema(a) => Ok(ToolRequest::plain("tool_schema", json!({ "name": a.tool }))),
        ToolCmd::Raw(raw) => {
            policy.check(&raw.tool, None)?;
            let arguments = read_json_input(&raw.bypass, bctx.cwd)?
                .ok_or(RequestError::InvalidUsage("raw requires --json or --input"))?;
            Ok(ToolRequest::plain(&raw.tool, arguments))
        }
        ToolCmd::Repl | ToolCmd::Completion { .. } => Err(RequestError::InvalidUsage(
            "non-tool command has no MCP request",
        )),
    }
}

fn build_workspace(args: &WorkspaceArgs, bctx: &BuildCtx<'_>) -> Result<ToolRequest, RequestError> {
    let (cfg, cwd) = (bctx.cfg, bctx.cwd);
    if let Some(arguments) = read_json_input(&args.bypass, cwd)? {
        return Ok(ToolRequest::plain("workspace", arguments));
    }
    let action = args
        .action
        .as_ref()
        .ok_or(RequestError::MissingSubcommand("workspace"))?;
    let mut map = to_map(action)?;
    let mut derived = Vec::new();
    let mut selected = None;
    let mut needs_ws = true;
    match action {
        WorkspaceCmd::Files {
            files, dirs, full, ..
        } => {
            insert_opt(
                &mut map,
                "entry_type",
                (*files)
                    .then_some("file")
                    .or((*dirs).then_some("directory"))
                    .map(Into::into),
            );
            insert_if(&mut map, "view", "full", *full);
        }
        WorkspaceCmd::Read {
            path,
            lines,
            bytes,
            no_line_numbers,
            full,
            ..
        } => {
            let (clean, inline) = resolve_read_path(path, bctx, &mut selected)?;
            map.insert("path".into(), clean.into());
            let range = match (lines.as_deref(), bytes.as_deref()) {
                (Some(l), _) => Some(parse_lines_flag(l)?),
                (_, Some(b)) => Some(parse_bytes_flag(b)?),
                _ => inline,
            };
            if let Some(r) = range {
                map.insert("range".into(), serde_json::to_value(r)?);
            }
            insert_if(&mut map, "line_numbers", false, *no_line_numbers);
            insert_if(&mut map, "view", "full", *full);
        }
        WorkspaceCmd::Search {
            regex,
            literal,
            ignore_case,
            ..
        } => {
            insert_opt(
                &mut map,
                "mode",
                (*regex)
                    .then_some("regex")
                    .or((*literal).then_some("literal"))
                    .map(Into::into),
            );
            insert_if(&mut map, "case_sensitive", false, *ignore_case);
        }
        WorkspaceCmd::Status { full } => {
            insert_if(&mut map, "view", "full", *full);
            insert_profile(&mut map, cfg, &mut derived, "/embedding_profile");
        }
        WorkspaceCmd::Prepare { embed, .. } if *embed => {
            insert_profile(&mut map, cfg, &mut derived, "/embedding_profile");
        }
        WorkspaceCmd::Reset { scope } => {
            let wire = match scope.as_str() {
                "search-cache" | "search_cache_only" => "search_cache_only",
                "sync-tracking" | "sync_tracking_only" => "sync_tracking_only",
                other => other,
            };
            map.insert("scope".into(), wire.into());
            needs_ws = wire != "all";
        }
        WorkspaceCmd::Instructions { .. } | WorkspaceCmd::Prepare { .. } => {}
    }
    if needs_ws {
        insert_ws(&mut map, cfg, &mut derived);
    }
    Ok(ToolRequest::new(
        "workspace",
        Value::Object(map),
        derived,
        selected,
    ))
}

fn build_discover(args: &DiscoverArgs, bctx: &BuildCtx<'_>) -> Result<ToolRequest, RequestError> {
    let (cfg, cwd) = (bctx.cfg, bctx.cwd);
    if let Some(arguments) = read_json_input(&args.bypass, cwd)? {
        return Ok(ToolRequest::plain("discover", arguments));
    }
    if args.next {
        if args.mode.is_some()
            || args.top.limit.is_some()
            || args.top.offset.is_some()
            || args.top.cursor.is_some()
        {
            return Err(RequestError::InvalidUsage(
                "--next cannot combine with a mode, -n, --offset, or --cursor",
            ));
        }
        return build_next("discover", "/cursor", args.from_save.as_deref(), bctx);
    }
    let mode = args
        .mode
        .as_ref()
        .ok_or(RequestError::MissingSubcommand("discover"))?;
    let mut req = to_map(mode)?;
    let params = req
        .get_mut("params")
        .and_then(Value::as_object_mut)
        .ok_or(RequestError::NotJsonObject)?;
    let mut derived = Vec::new();
    let mut selected = None;
    enrich_discover_params(mode, params, bctx, &mut derived, &mut selected)?;
    let mut top = to_map(&args.top)?;
    insert_ws(&mut top, cfg, &mut derived);
    top.insert("request".into(), Value::Object(req));
    Ok(ToolRequest::new(
        "discover",
        Value::Object(top),
        derived,
        selected,
    ))
}

fn enrich_discover_params(
    mode: &DiscoverCmd,
    p: &mut Map<String, Value>,
    bctx: &BuildCtx<'_>,
    derived: &mut Vec<String>,
    selected: &mut Option<RefTarget>,
) -> Result<(), RequestError> {
    let cfg = bctx.cfg;
    let prof_ptr = "/request/params/embedding_profile";
    match mode {
        DiscoverCmd::WorkspaceOverview {
            full, readiness, ..
        } => {
            if *full {
                p.insert("detail".into(), "full".into());
            }
            if *readiness {
                insert_profile(p, cfg, derived, prof_ptr);
            }
        }
        DiscoverCmd::Lookup {
            name,
            fuzzy,
            exact,
            kind,
            min_score,
            scope,
        } => {
            let is_crate = kind.as_deref() == Some("crate");
            if *fuzzy || (!*exact && !is_crate && !name.contains("::")) {
                p.insert("fuzzy".into(), true.into());
                if !*fuzzy {
                    derived.push("/request/params/fuzzy".into());
                }
            }
            insert_opt(
                p,
                "kind",
                kind.as_deref().map(|k| k.replace('-', "_").into()),
            );
            insert_percent(p, "min_score", min_score.as_deref())?;
            apply_scope(p, scope, true)?;
        }
        DiscoverCmd::ByContent { mode, scope, .. } => {
            let wire = mode.map_or_else(
                || {
                    derived.push("/request/params/kind".into());
                    cfg.search_kind.clone()
                },
                |m| m.wire().to_owned(),
            );
            if matches!(wire.as_str(), "semantic" | "hybrid") {
                insert_profile(p, cfg, derived, prof_ptr);
            }
            p.insert("kind".into(), wire.into());
            apply_scope(p, scope, true)?;
        }
        DiscoverCmd::SimilarTo {
            anchor, threshold, ..
        } => {
            p.insert(
                "anchor".into(),
                nav_target_json(&parse_nav_target(anchor)?, bctx, selected)?,
            );
            insert_percent(p, "threshold", threshold.as_deref())?;
            insert_profile(p, cfg, derived, prof_ptr);
        }
        DiscoverCmd::Cluster {
            purpose,
            threshold,
            scope,
            ..
        } => {
            apply_scope(p, scope, false)?;
            insert_opt(
                p,
                "purpose",
                purpose.as_deref().map(|v| v.replace('-', "_").into()),
            );
            insert_percent(p, "threshold", threshold.as_deref())?;
            insert_profile(p, cfg, derived, prof_ptr);
        }
        DiscoverCmd::BySignature { scope, .. } | DiscoverCmd::ByAttribute { scope, .. } => {
            if scope.crate_name.is_none() {
                return Err(RequestError::InvalidUsage(
                    "this discover mode requires --crate",
                ));
            }
            apply_scope(p, scope, true)?;
        }
        DiscoverCmd::Structural { role, scope, .. } => {
            p.insert("role".into(), role.replace('-', "_").into());
            apply_scope(p, scope, true)?;
        }
        DiscoverCmd::StructuralSummary {
            role,
            crates,
            rules,
            scope,
            ..
        } => {
            if !crates.is_empty() && (scope.crate_name.is_some() || scope.module.is_some()) {
                return Err(RequestError::InvalidUsage(
                    "--crates conflicts with --crate/--module",
                ));
            }
            p.insert("role".into(), role.replace('-', "_").into());
            apply_scope(p, scope, true)?;
            if !crates.is_empty() {
                let norm: Vec<String> = crates.iter().map(|c| normalize_crate_name(c)).collect();
                p.insert("crate_names".into(), json!(norm));
            }
            if !rules.is_empty() {
                let parsed: Result<Vec<Value>, _> = rules.iter().map(|r| parse_rule(r)).collect();
                p.insert("rules".into(), Value::Array(parsed?));
            }
        }
        DiscoverCmd::ListContents {
            target, outline, ..
        } => {
            if let Some(t) = target.as_deref() {
                p.insert(
                    "target".into(),
                    nav_target_json(&parse_nav_target(t)?, bctx, selected)?,
                );
            }
            if *outline {
                p.insert("format".into(), "outline".into());
            }
        }
    }
    Ok(())
}

fn build_observe(args: &ObserveArgs, bctx: &BuildCtx<'_>) -> Result<ToolRequest, RequestError> {
    let (cfg, cwd) = (bctx.cfg, bctx.cwd);
    if let Some(arguments) = read_json_input(&args.bypass, cwd)? {
        return Ok(ToolRequest::plain("observe", arguments));
    }
    if args.next {
        if args.lens.is_some() {
            return Err(RequestError::InvalidUsage(
                "observe --next cannot combine with a lens subcommand",
            ));
        }
        return build_next("observe", "/request/params/cursor", None, bctx);
    }
    let lens = args
        .lens
        .as_ref()
        .ok_or(RequestError::MissingSubcommand("observe"))?;
    let mut req = to_map(lens)?;
    let params = req
        .get_mut("params")
        .and_then(Value::as_object_mut)
        .ok_or(RequestError::NotJsonObject)?;
    for (k, v) in to_map(&args.shared)? {
        params.insert(k, v);
    }
    let mut derived = Vec::new();
    let mut selected = None;
    match lens {
        ObserveCmd::Goto { target, .. } | ObserveCmd::Zoom { target, .. } => {
            merge_target(params, &parse_nav_target(target)?, bctx, &mut selected)?;
        }
        ObserveCmd::ShowBody { target, .. } => {
            maybe_merge_target(params, target.as_deref(), bctx, &mut selected)?;
        }
        ObserveCmd::ShowCallers {
            target,
            depth,
            page,
            caller_crate,
            ..
        } => {
            if let Some(d) = *depth {
                if d == 0 {
                    return Err(RequestError::InvalidUsage("--depth must be >= 1"));
                }
                if d > 1 {
                    if page.limit.is_some() || page.offset.is_some() || page.cursor.is_some() {
                        return Err(RequestError::InvalidUsage(
                            "call trees (--depth > 1) cannot combine with -n/--offset/--cursor",
                        ));
                    }
                    params.insert("include_call_trees".into(), true.into());
                    derived.push("/request/params/include_call_trees".into());
                }
            }
            maybe_merge_target(params, target.as_deref(), bctx, &mut selected)?;
            insert_opt(
                params,
                "caller_crate",
                caller_crate
                    .as_deref()
                    .map(|c| normalize_crate_name(c).into()),
            );
        }
        ObserveCmd::FollowTrail { target, steps, .. } => {
            maybe_merge_target(params, target.as_deref(), bctx, &mut selected)?;
            if !steps.is_empty() {
                let parsed: Result<Vec<Value>, _> =
                    steps.iter().map(|s| parse_trail_step(s)).collect();
                params.insert("steps".into(), Value::Array(parsed?));
            }
        }
    }
    let mut top = Map::new();
    insert_ws(&mut top, cfg, &mut derived);
    top.insert("request".into(), Value::Object(req));
    Ok(ToolRequest::new(
        "observe",
        Value::Object(top),
        derived,
        selected,
    ))
}

fn build_codemap(
    args: &BuildCodemapArgs,
    bctx: &BuildCtx<'_>,
) -> Result<ToolRequest, RequestError> {
    let (cfg, cwd) = (bctx.cfg, bctx.cwd);
    if let Some(arguments) = read_json_input(&args.bypass, cwd)? {
        return Ok(ToolRequest::plain("build_codemap", arguments));
    }
    if args.prompt.is_none() && args.seeds.is_empty() {
        return Err(RequestError::InvalidUsage(
            "build-codemap requires a prompt or --seed",
        ));
    }
    let mut map = to_map(args)?;
    let mut derived = Vec::new();
    let mut selected = None;
    if !args.seeds.is_empty() {
        let mut resolved = Vec::with_capacity(args.seeds.len());
        for seed in &args.seeds {
            if !seed.starts_with('@') {
                resolved.push(seed.clone());
                continue;
            }
            let t = resolve_ctx_ref(bctx, seed)?;
            let qn = t
                .qualified_name
                .clone()
                .ok_or_else(|| StateError::IneligibleSeed(seed.clone()))?;
            selected = Some(t);
            resolved.push(qn);
        }
        map.insert("seed_qualified_names".into(), json!(resolved));
    }
    insert_ws(&mut map, cfg, &mut derived);
    if args.format.is_none() {
        insert_if(&mut map, "format", "outline", args.outline);
        insert_if(&mut map, "format", "mermaid", args.mermaid);
    }
    if args
        .embedding_policy
        .is_some_and(|p| p != EmbeddingPolicy::NoRerank)
    {
        insert_profile(&mut map, cfg, &mut derived, "/embedding_profile");
    }
    Ok(ToolRequest::new(
        "build_codemap",
        Value::Object(map),
        derived,
        selected,
    ))
}

fn to_map<T: serde::Serialize>(val: &T) -> Result<Map<String, Value>, RequestError> {
    match serde_json::to_value(val)? {
        Value::Object(mut map) => {
            strip_defaults(&mut map);
            Ok(map)
        }
        _ => Err(RequestError::NotJsonObject),
    }
}

fn strip_defaults(map: &mut Map<String, Value>) {
    map.retain(|k, v| match v {
        Value::Null | Value::Bool(false) => false,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => {
            strip_defaults(o);
            k == "params" || !o.is_empty()
        }
        _ => true,
    });
}

fn apply_scope(
    params: &mut Map<String, Value>,
    scope: &ScopeOpts,
    allow_module: bool,
) -> Result<(), RequestError> {
    if !allow_module && scope.module.is_some() {
        return Err(RequestError::InvalidUsage(
            "--module is not supported for discover cluster",
        ));
    }
    let mut sc = Map::new();
    let norm = scope.crate_name.as_deref().map(normalize_crate_name);
    if let Some(c) = norm.as_deref() {
        sc.insert("crate_name".into(), c.into());
    }
    if let Some(m) = scope.module.as_deref() {
        let full = match norm.as_deref() {
            Some(c) if !m.contains("::") => format!("{c}::{m}"),
            _ => m.to_owned(),
        };
        sc.insert("module".into(), full.into());
    }
    if !sc.is_empty() {
        params.insert("scope".into(), Value::Object(sc));
    }
    insert_if(params, "include_tests", true, scope.tests);
    insert_if(params, "include_examples", true, scope.examples);
    Ok(())
}

fn build_next(
    tool: &'static str,
    ptr: &str,
    from_save: Option<&Path>,
    bctx: &BuildCtx<'_>,
) -> Result<ToolRequest, RequestError> {
    let page = plan_next(bctx.state, tool, from_save, bctx.cwd)?;
    Ok(ToolRequest::new(
        tool,
        continuation_request(&page, &bctx.cfg.workspace),
        vec![ptr.into()],
        None,
    ))
}

fn resolve_read_path(
    path: &str,
    bctx: &BuildCtx<'_>,
    selected: &mut Option<RefTarget>,
) -> Result<(String, Option<ReadRange>), RequestError> {
    if !path.starts_with('@') {
        return Ok(parse_read_range(path)?);
    }
    let t = resolve_ctx_ref(bctx, path)?;
    let f = t.file.clone().ok_or(RequestError::InvalidUsage(
        "referenced target has no file path for workspace read",
    ))?;
    let r = t.line_start.map(|s| ReadRange::Lines {
        start: s as usize,
        end: t.line_end.unwrap_or(s) as usize,
    });
    *selected = Some(t);
    Ok((f, r))
}

fn insert_percent(
    map: &mut Map<String, Value>,
    key: &str,
    raw: Option<&str>,
) -> Result<(), RequestError> {
    if let Some(v) = raw {
        map.insert(key.into(), json!(parse_percent(v)?));
    }
    Ok(())
}

fn resolve_ctx_ref(bctx: &BuildCtx<'_>, raw: &str) -> Result<RefTarget, RequestError> {
    Ok(resolve_ref(
        bctx.state,
        raw,
        &bctx.cfg.workspace,
        bctx.artifact_id,
        bctx.now_secs,
    )?)
}

fn maybe_merge_target(
    map: &mut Map<String, Value>,
    target: Option<&str>,
    bctx: &BuildCtx<'_>,
    selected: &mut Option<RefTarget>,
) -> Result<(), RequestError> {
    if let Some(t) = target {
        merge_target(map, &parse_nav_target(t)?, bctx, selected)?;
    }
    Ok(())
}

fn insert_opt(map: &mut Map<String, Value>, key: &str, val: Option<Value>) {
    if let Some(v) = val {
        map.insert(key.into(), v);
    }
}

fn insert_if(map: &mut Map<String, Value>, key: &str, val: impl Into<Value>, flag: bool) {
    if flag {
        map.insert(key.into(), val.into());
    }
}

fn nav_target_json(
    target: &NavTarget,
    bctx: &BuildCtx<'_>,
    selected: &mut Option<RefTarget>,
) -> Result<Value, RequestError> {
    let mut m = Map::new();
    merge_target(&mut m, target, bctx, selected)?;
    Ok(Value::Object(m))
}

fn merge_target(
    map: &mut Map<String, Value>,
    target: &NavTarget,
    bctx: &BuildCtx<'_>,
    selected: &mut Option<RefTarget>,
) -> Result<(), RequestError> {
    match target {
        NavTarget::Ref(raw) => {
            let t = resolve_ctx_ref(bctx, raw)?;
            target_to_fields(&t, map);
            *selected = Some(t);
        }
        NavTarget::NodeId(id) => {
            map.insert("node_id".into(), id.clone().into());
        }
        NavTarget::FileSpan {
            file,
            line_start,
            line_end,
        } => {
            map.insert("file".into(), file.clone().into());
            map.insert("line_start".into(), (*line_start).into());
            map.insert("line_end".into(), (*line_end).into());
        }
        NavTarget::File(f) => {
            map.insert("file".into(), f.clone().into());
        }
        NavTarget::QualifiedName(q) => {
            map.insert("qualified_name".into(), q.clone().into());
        }
    }
    Ok(())
}

fn insert_ws(map: &mut Map<String, Value>, cfg: &ResolvedConfig, derived: &mut Vec<String>) {
    map.insert(
        "workspace".into(),
        cfg.workspace.to_string_lossy().into_owned().into(),
    );
    derived.push("/workspace".into());
}

fn insert_profile(
    map: &mut Map<String, Value>,
    cfg: &ResolvedConfig,
    derived: &mut Vec<String>,
    ptr: &str,
) {
    if let Some(prof) = cfg.profile.as_deref() {
        map.insert("embedding_profile".into(), prof.into());
        derived.push(ptr.to_owned());
    }
}

#[cfg(test)]
#[path = "../tests/request-tests.rs"]
mod tests;
