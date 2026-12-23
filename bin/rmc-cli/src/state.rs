//! Serde session state (`@1`, `@CALL:ROW`, `@last`) and `--next` paging.

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{anchor, xdg_dir};

pub(crate) const STATE_VERSION: u32 = 1;
pub(crate) const MAX_CALL_SETS: usize = 32;
pub(crate) const STATE_TTL_SECS: u64 = 86_400;

const TERM_VARS: [&str; 4] = [
    "TMUX_PANE",
    "TERM_SESSION_ID",
    "KITTY_WINDOW_ID",
    "WT_SESSION",
];

/// One addressable row captured from an MCP tool response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RefTarget {
    pub(crate) qualified_name: Option<String>,
    pub(crate) node_id: Option<String>,
    pub(crate) file: Option<String>,
    pub(crate) line_start: Option<u32>,
    pub(crate) line_end: Option<u32>,
    pub(crate) byte_start: Option<u32>,
    pub(crate) byte_end: Option<u32>,
    pub(crate) kind: Option<String>,
    pub(crate) label: Option<String>,
    pub(crate) ambiguous: bool,
    pub(crate) section: Option<String>,
    pub(crate) file_mtime: Option<u64>,
    pub(crate) file_len: Option<u64>,
    #[serde(default)]
    pub(crate) captured_at: Option<u64>,
    #[serde(default)]
    pub(crate) from_stale: bool,
    #[serde(default)]
    pub(crate) snapshot: Option<String>,
}

/// Tagged continuation payload covering all 3 MCP paging contracts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PageContinuation {
    Discover {
        mode: String,
        request: Option<Value>,
        cursor: String,
    },
    ObserveCursor {
        lens: String,
        cursor: String,
    },
    ObserveNextStep {
        lens: String,
        next_step: Value,
    },
}

/// Concrete reason a stored reference is refused as stale.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum StaleReason {
    #[error("reference belongs to a different workspace")]
    WorkspaceMismatch,
    #[error("reference belongs to a different artifact root")]
    ArtifactMismatch,
    #[error("reference expired")]
    Expired,
    #[error("source call was answered from a stale snapshot")]
    StaleAnswer,
    #[error("file '{0}' changed on disk since capture")]
    FileChanged(String),
    #[error("graph snapshot changed since capture")]
    SnapshotMismatch,
}

/// Three-state freshness (`Fresh`/`Unknown` allowed; `Stale` refused).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Freshness {
    Fresh,
    Unknown,
    Stale(StaleReason),
}

/// Typed errors returned by session state lookup, persistence, and paging.
#[must_use]
#[derive(Debug, thiserror::Error)]
pub(crate) enum StateError {
    #[error("invalid reference '{0}': expected @N, @CALL:ROW, or @last")]
    InvalidRef(String),
    #[error("no numbered results available in this session")]
    NoResultSet,
    #[error("reference '{raw}' out of range (set has {len} rows)")]
    RowOutOfRange { raw: String, len: usize },
    #[error("no previous target recorded for @last")]
    NoLastTarget,
    #[error("stale reference: {0}")]
    Stale(StaleReason),
    #[error("no continuation available for '{0} --next'")]
    NoContinuation(&'static str),
    #[error("one-shot discover query not persisted; pass --from-save PATH or --persist-queries")]
    QueryNotPersisted,
    #[error("reference '{0}' cannot be used as a codemap seed (missing qualified_name)")]
    IneligibleSeed(String),
    #[error("state store i/o error: {0}")]
    Io(#[from] io::Error),
    #[error("state JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CallSet {
    id: u64,
    tool: String,
    created_at: u64,
    stale: bool,
    snapshot: Option<String>,
    rows: Vec<RefTarget>,
}

/// Outcome metadata extracted once per MCP call for both `state` and `format`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Extracted {
    pub(crate) rows: Vec<RefTarget>,
    pub(crate) next_page: Option<PageContinuation>,
    pub(crate) stale: bool,
    pub(crate) snapshot: Option<String>,
    pub(crate) diagnostics: Vec<String>,
    pub(crate) text_block: Option<String>,
}

/// Private terminal-scoped session state persisted atomically via `serde`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SessionState {
    version: u32,
    workspace: String,
    artifact_id: String,
    next_call_id: u64,
    calls: Vec<CallSet>,
    pub(crate) last_target: Option<RefTarget>,
    last_page: Option<PageContinuation>,
    last_snapshot: Option<String>,
}

impl SessionState {
    pub(crate) fn new(workspace: &Path, artifact_id: &str) -> Self {
        Self {
            version: STATE_VERSION,
            workspace: canon_str(workspace),
            artifact_id: artifact_id.to_owned(),
            next_call_id: 1,
            ..Self::default()
        }
    }

    pub(crate) fn record_call(&mut self, tool: &str, ext: &Extracted, now_secs: u64) -> u64 {
        if let Some(snap) = &ext.snapshot {
            self.last_snapshot = Some(snap.clone());
        }
        if matches!(tool, "discover" | "observe") {
            self.last_page = ext.next_page.clone();
        }
        if ext.rows.is_empty() {
            return self.next_call_id.saturating_sub(1);
        }
        let id = self.next_call_id.max(1);
        self.next_call_id = id + 1;
        self.calls.push(CallSet {
            id,
            tool: tool.to_owned(),
            created_at: now_secs,
            stale: ext.stale,
            snapshot: ext.snapshot.clone(),
            rows: ext.rows.clone(),
        });
        if self.calls.len() > MAX_CALL_SETS {
            self.calls.drain(..self.calls.len() - MAX_CALL_SETS);
        }
        id
    }

    pub(crate) fn latest_rows(&self) -> &[RefTarget] {
        self.calls.last().map_or(&[], |c| c.rows.as_slice())
    }

    /// Disk-safe clone stripping discovery queries unless `persist_queries`.
    #[must_use]
    pub(crate) fn for_disk(&self, persist_queries: bool) -> Self {
        let mut copy = self.clone();
        if !persist_queries
            && let Some(PageContinuation::Discover { request, .. }) = &mut copy.last_page
        {
            *request = None;
        }
        copy
    }
}

/// Private `0700`/`0600` XDG file-locked session store (zero `/tmp`).
#[derive(Debug, Clone)]
pub(crate) struct StateStore {
    path: PathBuf,
    lock_path: PathBuf,
}

impl StateStore {
    pub(crate) fn open(
        workspace: &Path,
        artifact_id: &str,
        session_override: Option<&str>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, StateError> {
        let base = xdg_dir(env, "XDG_STATE_HOME", ".local/state", "rmc-cli/sessions");
        fs::create_dir_all(&base)?;
        set_mode(&base, 0o700);
        let term = session_override
            .map(str::to_owned)
            .or_else(|| TERM_VARS.into_iter().find_map(env))
            .unwrap_or_else(proc_session_id);
        let mut h = DefaultHasher::new();
        (env("USER"), canon_str(workspace), artifact_id, term).hash(&mut h);
        let key = format!("{:016x}", h.finish());
        Ok(Self {
            path: base.join(format!("{key}.json")),
            lock_path: base.join(format!("{key}.lock")),
        })
    }

    pub(crate) fn load(
        &self,
        workspace: &Path,
        artifact_id: &str,
    ) -> Result<SessionState, StateError> {
        let _lock = self.lock()?;
        let body = match fs::read_to_string(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(SessionState::new(workspace, artifact_id));
            }
            Err(e) => return Err(StateError::Io(e)),
        };
        let st: SessionState = serde_json::from_str(&body)?;
        Ok(match st.version == STATE_VERSION {
            true => st,
            false => SessionState::new(workspace, artifact_id),
        })
    }

    pub(crate) fn save(&self, state: &SessionState) -> Result<(), StateError> {
        let _lock = self.lock()?;
        let tmp = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(state)?))?;
        set_mode(&tmp, 0o600);
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn lock(&self) -> Result<File, StateError> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&self.lock_path)?;
        set_mode(&self.lock_path, 0o600);
        file.lock()?;
        Ok(file)
    }
}

/// Extracts rows, continuations, freshness markers, and text blocks.
#[must_use]
pub(crate) fn extract_outcome(
    tool: &str,
    request_args: &Value,
    result: &Value,
    workspace: &Path,
    persist_queries: bool,
) -> Extracted {
    let mut ext = Extracted::default();
    let Some(blocks) = result.get("content").and_then(Value::as_array) else {
        return ext;
    };
    let text_at = |i: usize| blocks.get(i)?.get("text")?.as_str();
    ext.text_block = text_at(1).map(str::to_owned);
    let Some(payload) = text_at(0).and_then(|s| serde_json::from_str::<Value>(s).ok()) else {
        return ext;
    };
    if let Some(diags) = payload.get("diagnostics").and_then(Value::as_array) {
        for d in diags {
            let kind = first_ptr_str(d, &["/kind", "/code"]).unwrap_or_default();
            ext.stale |= kind == "stale_answer";
            if ext.snapshot.is_none() {
                ext.snapshot = first_ptr_str(d, &["/snapshot_fingerprint"]);
            }
            let msg = first_ptr_str(d, &["/message"]).unwrap_or(kind);
            if !msg.is_empty() {
                ext.diagnostics.push(msg);
            }
        }
    }
    if ext.snapshot.is_none() {
        ext.snapshot = first_ptr_str(
            &payload,
            &[
                "/data/coverage/snapshot_fingerprint",
                "/coverage/snapshot_fingerprint",
            ],
        );
    }
    extract_rows(&payload, workspace, &mut ext.rows);
    if payload.get("paths_block").is_some()
        && ext.rows.is_empty()
        && let Some(block) = ext.text_block.take()
    {
        for line in block.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let (file_mtime, file_len) = file_meta(&workspace.join(line));
            ext.rows.push(RefTarget {
                file: Some(line.into()),
                file_mtime,
                file_len,
                ..RefTarget::default()
            });
        }
    }
    ext.next_page = extract_continuation(tool, request_args, &payload, persist_queries);
    ext
}

/// Resolves `@N`, `@CALL:ROW`, or `@last` with freshness checks.
pub(crate) fn resolve_ref(
    state: &SessionState,
    raw: &str,
    workspace: &Path,
    artifact_id: &str,
    now_secs: u64,
) -> Result<RefTarget, StateError> {
    if state.workspace != canon_str(workspace) {
        return Err(StateError::Stale(StaleReason::WorkspaceMismatch));
    }
    if state.artifact_id != artifact_id {
        return Err(StateError::Stale(StaleReason::ArtifactMismatch));
    }
    let verify = |stale, ts, snap: Option<&str>| {
        if let Freshness::Stale(r) =
            check_call_freshness(stale, ts, snap, state.last_snapshot.as_deref(), now_secs)
        {
            return Err(StateError::Stale(r));
        }
        Ok(())
    };
    let target = if raw == "@last" {
        let t = state.last_target.clone().ok_or(StateError::NoLastTarget)?;
        verify(t.from_stale, t.captured_at, t.snapshot.as_deref())?;
        t
    } else {
        let invalid = || StateError::InvalidRef(raw.to_owned());
        let body = raw.strip_prefix('@').ok_or_else(invalid)?;
        let (set, idx) = if let Some((c_s, r_s)) = body.split_once(':') {
            let cid: u64 = c_s.parse().map_err(|_| invalid())?;
            let row: usize = r_s.parse().map_err(|_| invalid())?;
            let call = state
                .calls
                .iter()
                .find(|c| c.id == cid)
                .ok_or(StateError::NoResultSet)?;
            (call, row)
        } else {
            let row: usize = body.parse().map_err(|_| invalid())?;
            (state.calls.last().ok_or(StateError::NoResultSet)?, row)
        };
        verify(set.stale, Some(set.created_at), set.snapshot.as_deref())?;
        if idx == 0 || idx > set.rows.len() {
            return Err(StateError::RowOutOfRange {
                raw: raw.to_owned(),
                len: set.rows.len(),
            });
        }
        let mut t = set.rows[idx - 1].clone();
        (t.captured_at, t.from_stale, t.snapshot) =
            (Some(set.created_at), set.stale, set.snapshot.clone());
        t
    };
    check_file_freshness(&target, workspace)?;
    Ok(target)
}

/// Plans `discover --next` or `observe --next` (with `--from-save`).
pub(crate) fn plan_next(
    state: &SessionState,
    tool: &'static str,
    from_save: Option<&Path>,
    cwd: &Path,
) -> Result<PageContinuation, StateError> {
    if let Some(path) = from_save {
        let rec: Value = serde_json::from_str(&fs::read_to_string(anchor(cwd, path))?)?;
        let ext = extract_outcome(
            tool,
            rec.get("arguments").unwrap_or(&Value::Null),
            rec.get("response").unwrap_or(&Value::Null),
            cwd,
            true,
        );
        return ext.next_page.ok_or(StateError::NoContinuation(tool));
    }
    let page = state
        .last_page
        .clone()
        .ok_or(StateError::NoContinuation(tool))?;
    match (&page, tool) {
        (PageContinuation::Discover { request: None, .. }, "discover") => {
            Err(StateError::QueryNotPersisted)
        }
        (PageContinuation::Discover { .. }, "discover")
        | (
            PageContinuation::ObserveCursor { .. } | PageContinuation::ObserveNextStep { .. },
            "observe",
        ) => Ok(page),
        _ => Err(StateError::NoContinuation(tool)),
    }
}

/// Converts a [`RefTarget`] into MCP navigation fields.
pub(crate) fn target_to_fields(t: &RefTarget, map: &mut Map<String, Value>) {
    if (t.ambiguous || t.qualified_name.is_none())
        && let (Some(f), Some(bs), Some(be)) = (&t.file, t.byte_start, t.byte_end)
    {
        map.insert("file".into(), f.clone().into());
        map.insert("byte_start".into(), bs.into());
        map.insert("byte_end".into(), be.into());
        return;
    }
    if let Some(qn) = t.qualified_name.as_ref() {
        map.insert("qualified_name".into(), qn.clone().into());
    } else if let Some(id) = t.node_id.as_ref() {
        map.insert("node_id".into(), id.clone().into());
    } else if let Some(f) = t.file.as_ref() {
        map.insert("file".into(), f.clone().into());
        if let Some(ls) = t.line_start {
            map.insert("line_start".into(), ls.into());
            map.insert("line_end".into(), t.line_end.unwrap_or(ls).into());
        }
    }
}

/// Builds a continuation JSON request for `--next`.
pub(crate) fn continuation_request(page: &PageContinuation, workspace: &Path) -> Value {
    let ws = workspace.to_string_lossy().into_owned();
    match page {
        PageContinuation::Discover {
            request, cursor, ..
        } => {
            let req = request.clone().unwrap_or(Value::Null);
            json!({ "workspace": ws, "cursor": cursor, "request": req })
        }
        PageContinuation::ObserveCursor { lens, cursor } => {
            json!({ "workspace": ws, "request": { "lens": lens, "params": { "cursor": cursor } } })
        }
        PageContinuation::ObserveNextStep { next_step, .. } => next_step
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| next_step.clone()),
    }
}

pub(crate) fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn check_call_freshness(
    stale: bool,
    created_at: Option<u64>,
    snap: Option<&str>,
    latest_snap: Option<&str>,
    now_secs: u64,
) -> Freshness {
    if stale {
        return Freshness::Stale(StaleReason::StaleAnswer);
    }
    if let Some(ts) = created_at
        && now_secs.saturating_sub(ts) > STATE_TTL_SECS
    {
        return Freshness::Stale(StaleReason::Expired);
    }
    match (snap, latest_snap) {
        (Some(a), Some(b)) if a != b => Freshness::Stale(StaleReason::SnapshotMismatch),
        (Some(_), Some(_)) => Freshness::Fresh,
        _ => Freshness::Unknown,
    }
}

fn check_file_freshness(target: &RefTarget, workspace: &Path) -> Result<(), StateError> {
    if let (Some(rel), Some(wm), Some(wl)) = (&target.file, target.file_mtime, target.file_len)
        && file_meta(&workspace.join(rel)) != (Some(wm), Some(wl))
    {
        return Err(StateError::Stale(StaleReason::FileChanged(rel.clone())));
    }
    Ok(())
}

fn extract_rows(payload: &Value, workspace: &Path, out: &mut Vec<RefTarget>) {
    for (ptr, sec) in [
        ("/data/candidates", None),
        ("/matches", None),
        ("/entries", None),
        ("/nodes", None),
        ("/data/callgraph/callers", Some("callers")),
        ("/data/callgraph/callees", Some("callees")),
    ] {
        if let Some(items) = payload.pointer(ptr).and_then(Value::as_array) {
            out.extend(items.iter().filter_map(|i| parse_row(i, sec, workspace)));
        }
    }
}

fn str_of(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| obj.get(*k)?.as_str())
        .map(str::to_owned)
}

fn u32_of(obj: &Map<String, Value>, keys: &[&str]) -> Option<u32> {
    keys.iter()
        .find_map(|k| obj.get(*k)?.as_u64())
        .and_then(|n| u32::try_from(n).ok())
}

fn parse_row(item: &Value, section: Option<&str>, workspace: &Path) -> Option<RefTarget> {
    let obj = item.as_object()?;
    let (file, qualified_name, node_id) = (
        str_of(obj, &["file", "path"]),
        str_of(obj, &["qualified_name", "name"]),
        str_of(obj, &["node_id", "id"]),
    );
    if file.is_none() && qualified_name.is_none() && node_id.is_none() {
        return None;
    }
    let (file_mtime, file_len) = file
        .as_deref()
        .map_or((None, None), |r| file_meta(&workspace.join(r)));
    let line_start = u32_of(obj, &["line_start", "line"]);
    let ambiguous = obj.get("ambiguous").and_then(Value::as_bool) == Some(true);
    Some(RefTarget {
        qualified_name,
        node_id,
        file,
        line_start,
        line_end: u32_of(obj, &["line_end"]).or(line_start),
        byte_start: u32_of(obj, &["byte_start"]),
        byte_end: u32_of(obj, &["byte_end"]),
        kind: str_of(obj, &["kind", "type"]),
        label: str_of(obj, &["preview", "summary"]),
        ambiguous,
        section: section.map(str::to_owned),
        file_mtime,
        file_len,
        ..RefTarget::default()
    })
}

fn first_ptr_str(v: &Value, ptrs: &[&str]) -> Option<String> {
    ptrs.iter()
        .find_map(|p| v.pointer(p)?.as_str())
        .map(str::to_owned)
}

fn extract_continuation(
    tool: &str,
    req: &Value,
    payload: &Value,
    persist_queries: bool,
) -> Option<PageContinuation> {
    match tool {
        "discover" => Some(PageContinuation::Discover {
            mode: first_ptr_str(req, &["/request/mode"]).unwrap_or_else(|| "lookup".into()),
            request: persist_queries
                .then(|| req.get("request").cloned())
                .flatten(),
            cursor: first_ptr_str(payload, &["/page/next_cursor"])?,
        }),
        "observe" => {
            let lens =
                first_ptr_str(req, &["/request/lens"]).unwrap_or_else(|| "show_callers".into());
            let data = payload.get("data").unwrap_or(payload);
            if let Some(cursor) = find_non_null(data, "next_cursor")
                .or_else(|| payload.pointer("/page/next_cursor"))
                .and_then(Value::as_str)
            {
                return Some(PageContinuation::ObserveCursor {
                    lens,
                    cursor: cursor.to_owned(),
                });
            }
            let next_step = find_non_null(data, "next_step")
                .or_else(|| payload.get("next_step").filter(|v| !v.is_null()))?
                .clone();
            Some(PageContinuation::ObserveNextStep { lens, next_step })
        }
        _ => None,
    }
}

fn find_non_null<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m
            .get(key)
            .filter(|val| !val.is_null())
            .or_else(|| m.values().find_map(|c| find_non_null(c, key))),
        Value::Array(xs) => xs.iter().find_map(|c| find_non_null(c, key)),
        _ => None,
    }
}

fn file_meta(path: &Path) -> (Option<u64>, Option<u64>) {
    fs::metadata(path).ok().map_or((None, None), |m| {
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        (mtime, Some(m.len()))
    })
}

fn canon_str(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn proc_session_id() -> String {
    fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|s| Some(s.rsplit_once(')')?.1.split_whitespace().nth(3)?.to_owned()))
        .unwrap_or_else(|| format!("pid-{}", std::process::id()))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

#[cfg(test)]
#[path = "../tests/state-tests.rs"]
mod tests;
