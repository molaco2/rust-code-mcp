// rmc-boundary: test-tooling
//! Dynamic target discovery so `perf_audit` works cleanly on any Rust workspace.

use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use serde_json::{Value, json};

use crate::stdio_client::ProfiledServer;

/// Concrete, real workspace targets discovered dynamically from the live graph.
#[derive(Debug, Clone)]
pub struct WorkspaceFixtures {
    pub workspace: String,
    pub primary_crate: String,
    pub primary_crate_node_id: String,
    pub secondary_crate: String,
    pub sample_dir: String,
    pub sample_file: String,
    pub sample_mod_file: Option<String>,
    pub sample_mod_line: Option<u32>,
    pub sample_mod_qname: String,
    pub sample_fn_qname: String,
    pub sample_fn_short: String,
    pub sample_fn_node_id: String,
    pub sample_fn_file: String,
    pub sample_fn_line_start: u32,
    pub sample_fn_line_end: u32,
    pub sample_fn_byte_start: u32,
    pub sample_fn_byte_end: u32,
    pub sample_long_fn_qname: String,
    pub sample_called_fn_qname: String,
    pub sample_search_query: String,
    pub sample_literal: String,
    pub seeded_query: String,
    pub embedding_profile: String,
    pub has_cached_embeddings: bool,
}

/// Inspect the already-prepared workspace via untimed setup calls to pick rich targets.
pub fn discover_fixtures(
    server: &mut ProfiledServer,
    workspace: &Path,
    seeded_query: &str,
) -> Result<WorkspaceFixtures> {
    let ws = workspace.display().to_string();
    let timeout = Duration::from_secs(60);

    let overview = require_ok_payload(
        server,
        "discover",
        json!({
            "workspace": ws,
            "request": {
                "mode": "workspace_overview",
                "params": {
                    "profile": "landing",
                    "detail": "compact",
                    "include_metrics": true
                }
            }
        }),
        timeout,
    )?;
    let (primary_crate, secondary_crate) = pick_crates(&overview)?;
    let primary_crate_node_id = resolve_node_id(server, &ws, &primary_crate, timeout)?;

    let files_payload = require_ok_payload(
        server,
        "workspace",
        json!({
            "workspace": ws,
            "action": "files",
            "entry_type": "file",
            "extensions": ["rs"],
            "limit": 200,
            "view": "full"
        }),
        timeout,
    )?;
    let (sample_file, sample_dir) = pick_sample_file_and_dir(&files_payload)?;
    let (sample_mod_file, sample_mod_line) = find_mod_declaration_line(workspace, &files_payload);

    let contents = require_ok_payload(
        server,
        "discover",
        json!({
            "workspace": ws,
            "limit": 100,
            "request": {
                "mode": "list_contents",
                "params": {
                    "target": { "qualified_name": primary_crate },
                    "recursive": true,
                    "max_depth": 4,
                    "include_modules": true
                }
            }
        }),
        timeout,
    )?;

    let sample_mod_qname = pick_module_qname(&contents, &primary_crate);
    let (mut fn_target, long_fn_qname) = pick_callable_targets(&contents, &primary_crate)?;
    fn_target.node_id = resolve_node_id(server, &ws, &fn_target.qname, timeout)?;
    let sample_called_fn_qname = pick_called_callable(
        server,
        &ws,
        &contents,
        &secondary_crate,
        &fn_target.qname,
        timeout,
    );

    let sample_fn_short = fn_target
        .qname
        .rsplit("::")
        .next()
        .unwrap_or("new")
        .to_owned();

    Ok(WorkspaceFixtures {
        workspace: ws,
        primary_crate: primary_crate.clone(),
        primary_crate_node_id,
        secondary_crate,
        sample_dir,
        sample_file,
        sample_mod_file,
        sample_mod_line,
        sample_mod_qname,
        sample_fn_qname: fn_target.qname,
        sample_fn_short: sample_fn_short.clone(),
        sample_fn_node_id: fn_target.node_id,
        sample_fn_file: fn_target.file,
        sample_fn_line_start: fn_target.line_start,
        sample_fn_line_end: fn_target.line_end,
        sample_fn_byte_start: fn_target.byte_start,
        sample_fn_byte_end: fn_target.byte_end,
        sample_long_fn_qname: long_fn_qname,
        sample_called_fn_qname,
        sample_search_query: format!("{primary_crate} {sample_fn_short}"),
        sample_literal: sample_fn_short,
        seeded_query: seeded_query.to_owned(),
        embedding_profile: "local-cpu-small".to_owned(),
        has_cached_embeddings: false,
    })
}

struct CallableTarget {
    qname: String,
    node_id: String,
    file: String,
    line_start: u32,
    line_end: u32,
    byte_start: u32,
    byte_end: u32,
}

fn require_ok_payload(
    server: &mut ProfiledServer,
    tool: &str,
    args: Value,
    timeout: Duration,
) -> Result<Value> {
    let outcome = server.call_tool(tool, args, timeout)?;
    if !outcome.rpc_ok {
        return Err(anyhow!(
            "fixture discovery call `{tool}` failed: {}",
            outcome.error_detail.unwrap_or_default()
        ));
    }
    outcome
        .payload
        .context("fixture discovery call returned non-JSON payload")
}

fn resolve_node_id(
    server: &mut ProfiledServer,
    workspace: &str,
    qname: &str,
    timeout: Duration,
) -> Result<String> {
    let payload = require_ok_payload(
        server,
        "observe",
        json!({
            "workspace": workspace,
            "request": {
                "lens": "goto",
                "params": {
                    "qualified_name": qname,
                    "ids": "full"
                }
            }
        }),
        timeout,
    )?;
    for ptr in [
        "/data/focal_node/node_id",
        "/data/focal_node/id",
        "/data/focus/node_id",
        "/data/focus/id",
    ] {
        if let Some(id) = payload.pointer(ptr).and_then(Value::as_str)
            && !id.is_empty()
        {
            return Ok(id.to_owned());
        }
    }
    Err(anyhow!(
        "observe(goto, ids=full) for `{qname}` did not return a node_id: {payload}"
    ))
}

fn pick_crates(overview: &Value) -> Result<(String, String)> {
    let rows = overview
        .pointer("/data/candidates")
        .and_then(Value::as_array)
        .or_else(|| overview.pointer("/data/crates").and_then(Value::as_array))
        .ok_or_else(|| anyhow!("workspace_overview missing crate list: {overview}"))?;

    let mut names = Vec::new();
    for row in rows {
        let name = row
            .get("crate_name")
            .or_else(|| row.get("qualified_name"))
            .or_else(|| row.get("name"))
            .and_then(Value::as_str);
        if let Some(name) = name {
            let clean = name.split("::").next().unwrap_or(name).to_owned();
            if !names.contains(&clean) {
                names.push(clean);
            }
        }
    }
    let primary = names
        .first()
        .cloned()
        .ok_or_else(|| anyhow!("workspace_overview returned 0 crates"))?;
    let secondary = names.get(1).cloned().unwrap_or_else(|| primary.clone());
    Ok((primary, secondary))
}

fn pick_sample_file_and_dir(files_payload: &Value) -> Result<(String, String)> {
    let entries = files_payload
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("workspace(files) missing entries: {files_payload}"))?;
    let mut best_file: Option<String> = None;
    for entry in entries {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        if path.ends_with("/src/lib.rs") || path == "src/lib.rs" {
            best_file = Some(path.to_owned());
            break;
        }
        if best_file.is_none() && path.ends_with(".rs") {
            best_file = Some(path.to_owned());
        }
    }
    let file = best_file.ok_or_else(|| anyhow!("no .rs file found in workspace(files)"))?;
    let dir = Path::new(&file)
        .parent()
        .map(|p| p.display().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "crates".to_owned());
    Ok((file, dir))
}

fn find_mod_declaration_line(
    workspace: &Path,
    files_payload: &Value,
) -> (Option<String>, Option<u32>) {
    let Some(entries) = files_payload.get("entries").and_then(Value::as_array) else {
        return (None, None);
    };
    for entry in entries {
        let Some(rel) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let is_crate_root_or_mod = !rel.starts_with('.')
            && (rel == "src/lib.rs" || rel.ends_with("/src/lib.rs") || rel.ends_with("/mod.rs"));
        if !is_crate_root_or_mod {
            continue;
        }
        let Ok(content) = fs::read_to_string(workspace.join(rel)) else {
            continue;
        };
        for (idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            let is_mod = (trimmed.starts_with("pub mod ") || trimmed.starts_with("mod "))
                && trimmed.ends_with(';')
                && !trimmed.contains("tests");
            if is_mod {
                return (Some(rel.to_owned()), Some((idx + 1) as u32));
            }
        }
    }
    (None, None)
}

fn pick_module_qname(contents: &Value, fallback: &str) -> String {
    let Some(rows) = contents
        .pointer("/data/candidates")
        .and_then(Value::as_array)
    else {
        return fallback.to_owned();
    };
    for row in rows {
        let kind = row
            .get("node_kind")
            .or_else(|| row.get("item_kind"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if kind == "module"
            && let Some(qname) = row.get("qualified_name").and_then(Value::as_str)
        {
            return qname.to_owned();
        }
    }
    fallback.to_owned()
}

fn pick_callable_targets(
    contents: &Value,
    primary_crate: &str,
) -> Result<(CallableTarget, String)> {
    let rows = contents
        .pointer("/data/candidates")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("list_contents missing candidates"))?;

    let mut chosen: Option<CallableTarget> = None;
    let mut longest: Option<(u32, String)> = None;

    for row in rows {
        let item_kind = row.get("item_kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(item_kind, "function" | "method" | "assoc_function") {
            continue;
        }
        let Some(qname) = row.get("qualified_name").and_then(Value::as_str) else {
            continue;
        };
        let file = row
            .get("file")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let line_start = row.get("line_start").and_then(Value::as_u64).unwrap_or(1) as u32;
        let line_end = row
            .get("line_end")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(line_start)) as u32;
        let byte_start = row.get("byte_start").and_then(Value::as_u64).unwrap_or(0) as u32;
        let byte_end = row.get("byte_end").and_then(Value::as_u64).unwrap_or(0) as u32;
        if file.is_empty() {
            continue;
        }
        let span_lines = line_end.saturating_sub(line_start) + 1;
        if longest
            .as_ref()
            .is_none_or(|(best_lines, _)| span_lines > *best_lines)
        {
            longest = Some((span_lines, qname.to_owned()));
        }
        if chosen.is_none() && span_lines >= 5 {
            chosen = Some(CallableTarget {
                qname: qname.to_owned(),
                node_id: String::new(),
                file,
                line_start,
                line_end,
                byte_start,
                byte_end,
            });
        }
    }

    let first = chosen
        .or_else(|| fallback_any_item(rows))
        .ok_or_else(|| anyhow!("no callable item found in crate `{primary_crate}`"))?;
    let long_qname = longest
        .map(|(_, qname)| qname)
        .unwrap_or_else(|| first.qname.clone());
    Ok((first, long_qname))
}

fn pick_called_callable(
    server: &mut ProfiledServer,
    workspace: &str,
    primary_contents: &Value,
    secondary_crate: &str,
    fallback: &str,
    timeout: Duration,
) -> String {
    if let Some(found) = find_callable_with_cursor(server, workspace, primary_contents, timeout) {
        return found;
    }
    if let Ok(secondary_contents) = require_ok_payload(
        server,
        "discover",
        json!({
            "workspace": workspace,
            "limit": 80,
            "request": {
                "mode": "list_contents",
                "params": {
                    "target": { "qualified_name": secondary_crate },
                    "recursive": true,
                    "max_depth": 4,
                    "pub_only": true
                }
            }
        }),
        timeout,
    ) && let Some(found) =
        find_callable_with_cursor(server, workspace, &secondary_contents, timeout)
    {
        return found;
    }
    fallback.to_owned()
}

fn find_callable_with_cursor(
    server: &mut ProfiledServer,
    workspace: &str,
    contents: &Value,
    timeout: Duration,
) -> Option<String> {
    let rows = contents.pointer("/data/candidates")?.as_array()?;
    let mut probed = 0_usize;
    for row in rows {
        let item_kind = row.get("item_kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(item_kind, "function" | "method" | "assoc_function") {
            continue;
        }
        let Some(qname) = row.get("qualified_name").and_then(Value::as_str) else {
            continue;
        };
        probed += 1;
        if let Ok(outcome) = server.call_tool(
            "observe",
            json!({
                "workspace": workspace,
                "request": {
                    "lens": "show_callers",
                    "params": {
                        "qualified_name": qname,
                        "list": "callers",
                        "offset": 0,
                        "limit": 2
                    }
                }
            }),
            timeout,
        ) && outcome.rpc_ok
            && outcome
                .payload
                .as_ref()
                .and_then(|v| v.pointer("/page/next_cursor"))
                .and_then(Value::as_str)
                .is_some()
        {
            return Some(qname.to_owned());
        }
        if probed >= 24 {
            break;
        }
    }
    None
}

fn fallback_any_item(rows: &[Value]) -> Option<CallableTarget> {
    for row in rows {
        let Some(qname) = row.get("qualified_name").and_then(Value::as_str) else {
            continue;
        };
        let Some(file) = row.get("file").and_then(Value::as_str) else {
            continue;
        };
        return Some(CallableTarget {
            qname: qname.to_owned(),
            node_id: String::new(),
            file: file.to_owned(),
            line_start: row.get("line_start").and_then(Value::as_u64).unwrap_or(1) as u32,
            line_end: row.get("line_end").and_then(Value::as_u64).unwrap_or(1) as u32,
            byte_start: row.get("byte_start").and_then(Value::as_u64).unwrap_or(0) as u32,
            byte_end: row.get("byte_end").and_then(Value::as_u64).unwrap_or(0) as u32,
        });
    }
    None
}
