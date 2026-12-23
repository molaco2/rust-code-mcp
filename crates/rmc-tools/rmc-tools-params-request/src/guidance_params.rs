//! Central parameter-shape and invocation guidance for canonical tools.
//!
//! The rmcp `Parameters<T>` extractor answers a malformed `discover`/`observe`
//! call with a bare serde message ("missing field `request`") that teaches the
//! caller nothing about the required `{"workspace": ..., "request": {mode|lens, params}}`
//! wrapper, and the extractor has no hook to customize that error. The router therefore
//! accepts the raw argument object for these two tools (publishing the identical input
//! schema via an explicit `#[tool(input_schema = ...)]`) and parses here instead: a
//! pre-dispatch serde failure is answered with the wrapper shape, a bounded normalized
//! echo when the intended request can be recognized, and one compact valid example —
//! before any endpoint code runs. Valid shapes go through the exact same derived
//! `Deserialize` impls the extractor used, so accepted payloads are unchanged. The same
//! authority also supplies compact examples for `tool_schema` across all registered tools.

use std::cell::RefCell;

use rmcp::ErrorData as McpError;
use serde::Deserialize;
use serde::de::{
    DeserializeSeed, Deserializer, EnumAccess, IntoDeserializer, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};
use serde_json::Value;

use crate::params::{
    ByAttributeParams, ByContentParams, BySignatureParams, CallListParam, ClusterParams,
    CrateTargetKind, DiscoverParams, ExportsKindParam, ListContentsParams, LookupParams,
    ObserveParams, ReadViewDetailParam, ReadViewIdStyleParam, SimilarToParams, StructuralParams,
    StructuralSummaryParams, TrailKindParam, WorkspaceOverviewParams, ZoomDirectionParam,
};
use crate::request_error::{
    DISCOVER_TOP_LEVEL, RequestError, TARGET_KIND_VALUES, request_error, value_text,
};

/// Raw MCP tool-call arguments, exactly as rmcp hands them to a tool handler.
pub type RawToolArgs = serde_json::Map<String, Value>;

/// Wire names of the `discover` request modes (`DiscoverRequest` variants).
const DISCOVER_MODES: &[&str] = &[
    "workspace_overview",
    "lookup",
    "by_content",
    "similar_to",
    "cluster",
    "by_signature",
    "by_attribute",
    "structural",
    "structural_summary",
    "list_contents",
];

/// Wire names of the `observe` request lenses (`ObserveRequest` variants).
const OBSERVE_LENSES: &[&str] = &["goto", "zoom", "show_body", "show_callers", "follow_trail"];

const DISCOVER_WRAPPER: &str =
    r#"{"workspace": "/abs/workspace", "request": {"mode": "...", "params": {...}}}"#;
const OBSERVE_WRAPPER: &str =
    r#"{"workspace": "/abs/workspace", "request": {"lens": "...", "params": {...}}}"#;

const DISCOVER_EXAMPLE: &str = r#"{"workspace":"/abs/workspace","request":{"mode":"lookup","params":{"name":"my_crate::module::item"}}}"#;
const OBSERVE_EXAMPLE: &str = r#"{"workspace":"/abs/workspace","request":{"lens":"goto","params":{"qualified_name":"my_crate::module::item","detail":"overview"}}}"#;

// On-point slice 1: the coverage detail and the neighbor list of the body and list lenses are
// opt-in; the third example of each verb asks for them. Part b: `profile` is a closed set
// (`landing` or `all`), and a paged call list keeps its filters in its cursor (send the cursor
// alone for page 2). Slice 2: after a source edit, `allow_stale_snapshot` answers at once from the
// last snapshot while the background rebuild runs (the answer carries `stale_answer`), and a
// semantic `requires_setup` names the prepare step with `embed_items` and the profile.
const DISCOVER_EXAMPLES: &[&str] = &[
    DISCOVER_EXAMPLE,
    r#"{"workspace":"/abs/workspace","request":{"mode":"by_content","params":{"query":"parse_request","kind":"text"}}}"#,
    r#"{"workspace":"/abs/workspace","include_coverage":true,"request":{"mode":"list_contents","params":{"target":{"qualified_name":"my_crate::module"}}}}"#,
    r#"{"workspace":"/abs/workspace","request":{"mode":"workspace_overview","params":{"profile":"all"}}}"#,
    r#"{"workspace":"/abs/workspace","allow_stale_snapshot":true,"request":{"mode":"lookup","params":{"name":"my_crate::module::item"}}}"#,
];
const OBSERVE_EXAMPLES: &[&str] = &[
    OBSERVE_EXAMPLE,
    r#"{"workspace":"/abs/workspace","request":{"lens":"show_callers","params":{"qualified_name":"my_crate::module::item","depth":1}}}"#,
    r#"{"workspace":"/abs/workspace","request":{"lens":"show_body","params":{"qualified_name":"my_crate::module::item","neighbor_limit":10,"include_coverage":true}}}"#,
    r#"{"workspace":"/abs/workspace","request":{"lens":"show_callers","params":{"qualified_name":"my_crate::module::item","list":"callers","limit":20,"caller_target_kinds":["lib","bin"]}}}"#,
    r#"{"workspace":"/abs/workspace","request":{"lens":"goto","params":{"qualified_name":"my_crate::module::item","allow_stale_snapshot":true}}}"#,
];
const BUILD_CODEMAP_EXAMPLES: &[&str] = &[
    r#"{"workspace":"/abs/workspace","task_prompt":"trace request routing","format":"outline"}"#,
    r#"{"workspace":"/abs/workspace","seed_qualified_names":["my_crate::module::item"],"format":"json"}"#,
];
const TOOL_SCHEMA_EXAMPLES: &[&str] = &[r#"{"name":"discover"}"#];
const SIMULATE_EXAMPLES: &[&str] = &[
    r#"{"workspace":"/abs/workspace","op":{"verb":"rename","target":{"kind":"qualified","path":"my_crate::module::item"},"new_name":"renamed_item"}}"#,
    r#"{"workspace":"/abs/workspace","op":{"verb":"rename","target":{"kind":"qualified","path":"my_crate::module::item"},"new_name":"renamed_item"},"allow_rebuild":false,"hunk_cursor":0,"hunk_limit":20}"#,
    r#"{"workspace":"/abs/workspace","delete_cascade":{"target":{"kind":"qualified","path":"my_crate::module::leaf"},"max_nodes":256,"mint_token":true}}"#,
];
const ACT_EXAMPLES: &[&str] = &[
    r#"{"workspace":"/abs/workspace","op":{"verb":"rename","target":{"kind":"qualified","path":"my_crate::module::item"},"new_name":"renamed_item"}}"#,
    r#"{"workspace":"/abs/workspace","action":"recover"}"#,
];
const WORKSPACE_EXAMPLES: &[&str] = &[
    r#"{"workspace":"/abs/workspace","action":"files","path":"src","extensions":["rs"],"limit":100}"#,
    r#"{"workspace":"/abs/workspace","action":"read","path":"src/lib.rs","range":{"mode":"lines","start_line":1,"end_line":80}}"#,
    r#"{"workspace":"/abs/workspace","action":"search","query":"my_item","mode":"literal"}"#,
    r#"{"workspace":"/abs/workspace","action":"instructions","target_path":"src/lib.rs"}"#,
    r#"{"workspace":"/abs/workspace","action":"status","view":"compact"}"#,
    r#"{"workspace":"/abs/workspace","action":"prepare","embed_items":false}"#,
    r#"{"workspace":"/abs/workspace","action":"prepare","embed_items":true,"embedding_profile":"openrouter-voyage-code-4"}"#,
    r#"{"workspace":"/abs/workspace","action":"reset","scope":"workspace"}"#,
];

/// Compact, authoritative invocation examples for every registered tool (5 default + 2 gated).
///
/// Unknown or retired tool names return an empty list. Keeping these examples beside the
/// invalid-parameter guidance prevents the router and error paths from drifting apart.
pub fn tool_schema_examples(name: &str) -> Vec<Value> {
    let examples: &[&str] = match name {
        "observe" => OBSERVE_EXAMPLES,
        "discover" => DISCOVER_EXAMPLES,
        "workspace" => WORKSPACE_EXAMPLES,
        "build_codemap" => BUILD_CODEMAP_EXAMPLES,
        "tool_schema" => TOOL_SCHEMA_EXAMPLES,
        "simulate" => SIMULATE_EXAMPLES,
        "act" => ACT_EXAMPLES,
        _ => &[],
    };

    examples
        .iter()
        .map(|example| {
            serde_json::from_str(example).expect("static tool-schema example is valid JSON")
        })
        .collect()
}

/// Per-verb wrapper description driving the shared guidance builder.
struct VerbGuide {
    verb: &'static str,
    /// Request selector key: `mode` for discover, `lens` for observe.
    selector: &'static str,
    /// Plural of the selector key for "valid modes/lenses" lists.
    selector_plural: &'static str,
    /// The sibling verb's selector, to catch mode/lens mixups.
    other_selector: &'static str,
    other_verb: &'static str,
    variants: &'static [&'static str],
    wrapper: &'static str,
    example: &'static str,
    /// Canonical keys accepted next to `request` at the top level.
    top_level_fields: &'static [&'static str],
    /// True when the params struct rejects unknown top-level keys (`observe`).
    closed_top_level: bool,
}

const DISCOVER_GUIDE: VerbGuide = VerbGuide {
    verb: "discover",
    selector: "mode",
    selector_plural: "modes",
    other_selector: "lens",
    other_verb: "observe",
    variants: DISCOVER_MODES,
    wrapper: DISCOVER_WRAPPER,
    example: DISCOVER_EXAMPLE,
    top_level_fields: &[
        "workspace",
        "request",
        "allow_stale_snapshot",
        "include_coverage",
        "limit",
        "offset",
        "summary",
        "cursor",
    ],
    closed_top_level: false,
};

const OBSERVE_GUIDE: VerbGuide = VerbGuide {
    verb: "observe",
    selector: "lens",
    selector_plural: "lenses",
    other_selector: "mode",
    other_verb: "discover",
    variants: OBSERVE_LENSES,
    wrapper: OBSERVE_WRAPPER,
    example: OBSERVE_EXAMPLE,
    top_level_fields: &["workspace", "request"],
    closed_top_level: true,
};

/// Parse raw `discover` tool arguments, enriching any serde failure with
/// wrapper-shape guidance. Valid shapes deserialize identically to the plain
/// `Parameters<DiscoverParams>` extractor.
pub fn parse_discover_params(args: RawToolArgs) -> Result<DiscoverParams, McpError> {
    let value = Value::Object(args);
    DiscoverParams::deserialize(&value)
        .map_err(|error| invalid_params_guidance(&DISCOVER_GUIDE, &value, &error))
}

/// Parse raw `observe` tool arguments, enriching any serde failure with
/// wrapper-shape guidance. Valid shapes deserialize identically to the plain
/// `Parameters<ObserveParams>` extractor.
pub fn parse_observe_params(args: RawToolArgs) -> Result<ObserveParams, McpError> {
    let value = Value::Object(args);
    ObserveParams::deserialize(&value)
        .map_err(|error| invalid_params_guidance(&OBSERVE_GUIDE, &value, &error))
}

/// Parse raw `discover` tool arguments, returning a direct envelope-v2 [`RequestError`] on failure
/// (`kind`, `field`, `value`, `accepted`, `example`, and validated `fix`) without legacy
/// `invalid_discover_params` prose scraping.
pub fn parse_discover_params_v2(args: RawToolArgs) -> Result<DiscoverParams, McpError> {
    let value = Value::Object(args);
    DiscoverParams::deserialize(&value)
        .map_err(|error| invalid_params_v2(&DISCOVER_GUIDE, &value, &error))
}

/// Parse raw `observe` tool arguments, returning a direct envelope-v2 [`RequestError`] on failure
/// (`kind`, `field`, `value`, `accepted`, `example`, and validated `fix`) without legacy
/// `invalid_observe_params` prose scraping.
pub fn parse_observe_params_v2(args: RawToolArgs) -> Result<ObserveParams, McpError> {
    let value = Value::Object(args);
    ObserveParams::deserialize(&value)
        .map_err(|error| invalid_params_v2(&OBSERVE_GUIDE, &value, &error))
}

/// Whether `fix` is a request of `tool` that parses (the shape only: a fix that cannot even be
/// parsed is not offered).
pub fn fix_parses(tool: &str, fix: &Value) -> bool {
    let Some(arguments) = fix.get("arguments").and_then(Value::as_object) else {
        return false;
    };
    let target = fix.get("tool").and_then(Value::as_str).unwrap_or(tool);
    match target {
        "discover" => DiscoverParams::deserialize(&Value::Object(arguments.clone())).is_ok(),
        "observe" => ObserveParams::deserialize(&Value::Object(arguments.clone())).is_ok(),
        // A setup step of another tool (`workspace`) is not checked here.
        _ => true,
    }
}

/// Construct a minimal runnable `fix` payload (`{tool, arguments}`) for a parse error when either
/// the normalized wrapper or the request with the offending unknown field stripped parses cleanly.
pub fn build_parse_error_fix(
    tool: &str,
    args: &Value,
    normalized: Option<&Value>,
    kind: &str,
    field: &str,
) -> Option<Value> {
    if let Some(normalized) = normalized
        && normalized != args
        && let Some(arguments) = normalized.as_object()
        && args_parse(tool, arguments)
    {
        return Some(serde_json::json!({ "tool": tool, "arguments": normalized }));
    }
    if kind == "unknown_field"
        && let Some(without) = without_field(args, field)
        && args_parse(tool, &without)
    {
        return Some(serde_json::json!({ "tool": tool, "arguments": Value::Object(without) }));
    }
    None
}

fn args_parse(tool: &str, arguments: &serde_json::Map<String, Value>) -> bool {
    let value = Value::Object(arguments.clone());
    match tool {
        "discover" => DiscoverParams::deserialize(&value).is_ok(),
        "observe" => ObserveParams::deserialize(&value).is_ok(),
        _ => false,
    }
}

fn invalid_params_v2(
    guide: &VerbGuide,
    value: &Value,
    serde_error: &serde_json::Error,
) -> McpError {
    let (hints, params_level_failure) = collect_guidance_hints(guide, value, serde_error);
    let failure = serde_error.to_string();
    let req_err = classify_parse_failure(guide.verb, value, &failure);
    let filtered_hints = hints
        .into_iter()
        .filter(|hint| !hint.is_empty() && !hint.starts_with("check `request.params`"))
        .filter(|hint| {
            req_err.accepted.is_empty()
                || !(hint.starts_with("unknown ") || hint.starts_with("valid "))
        })
        .collect::<Vec<_>>();

    let mut message = req_err.message();
    for hint in filtered_hints {
        message.push_str("; ");
        message.push_str(&hint);
    }
    if !params_level_failure {
        message.push_str(". Example: ");
        message.push_str(guide.example);
    }

    let mut data = match req_err.data() {
        Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    data.insert(
        "example".to_owned(),
        serde_json::from_str::<Value>(guide.example).expect("static example is valid JSON"),
    );
    let normalized = normalized_request_echo(guide, value);
    if let Some(fix) = build_parse_error_fix(
        guide.verb,
        value,
        normalized.as_ref(),
        req_err.kind,
        &req_err.field,
    ) && fix_parses(guide.verb, &fix)
    {
        data.insert("fix".to_owned(), fix);
    }
    McpError::invalid_params(message, Some(Value::Object(data)))
}

fn classify_parse_failure(tool: &str, args: &Value, failure: &str) -> RequestError {
    let located = locate_parse_failure(tool, args);
    let ticked = backticked(failure);
    if let Some(name) = failure
        .strip_prefix("unknown field ")
        .and(ticked.first().cloned())
    {
        let field = located.unwrap_or_else(|| name.clone());
        let accepted = ticked.iter().skip(1).cloned().collect::<Vec<_>>();
        return request_error("unknown_field", field).accepted(accepted);
    }
    if let Some(name) = failure
        .strip_prefix("missing field ")
        .and(ticked.first().cloned())
    {
        let field = located.unwrap_or_else(|| default_missing_path(tool, args, &name));
        return request_error("missing_field", field);
    }
    if let Some(name) = failure
        .strip_prefix("duplicate field ")
        .and(ticked.first().cloned())
    {
        return request_error("duplicate_field", located.unwrap_or(name));
    }
    if failure.starts_with("unknown variant ")
        && let Some(value) = ticked.first()
    {
        let field = located.unwrap_or_else(|| "request".to_owned());
        return request_error("unknown_value", field)
            .value(value.clone())
            .accepted(ticked.iter().skip(1).cloned());
    }
    if failure.starts_with("unknown target kind ")
        && let Some(value) = ticked.first()
    {
        let field = located.unwrap_or_else(|| "request".to_owned());
        return request_error("unknown_value", field)
            .value(value.clone())
            .detail("unknown target kind")
            .accepted(TARGET_KIND_VALUES);
    }
    if failure.starts_with("duplicate workspace root") {
        return request_error("conflicting_fields", "workspace")
            .detail("duplicate workspace root: send it once, as top-level `workspace`");
    }
    if failure.starts_with("conflicting workspace roots") {
        let nested = args
            .pointer("/request/params/directory")
            .cloned()
            .unwrap_or(Value::Null);
        let top = args.get("workspace").cloned().unwrap_or(Value::Null);
        return request_error("conflicting_fields", "request.params.directory")
            .value(nested.clone())
            .detail(format!(
                "the top-level `workspace` {} and the legacy `request.params.directory` {} differ; send only `workspace`",
                value_text(&top),
                value_text(&nested)
            ));
    }
    if let Some(rest) = failure.strip_prefix("invalid type: ") {
        let field = located.unwrap_or_else(|| "request".to_owned());
        return request_error("invalid_type", field).value(rest.to_owned());
    }
    if let Some(rest) = failure.strip_prefix("invalid value: string \"")
        && let Some((_, expected)) = rest.split_once("\", expected ")
        && matches!(
            expected,
            "\"mode\" or \"params\"" | "\"lens\" or \"params\""
        )
    {
        let selector = if expected.contains("\"mode\"") {
            "mode"
        } else {
            "lens"
        };
        let field = located.unwrap_or_else(|| "request".to_owned());
        return request_error("unknown_field", field).accepted([selector, "params"]);
    }
    if let Some(rest) = failure.strip_prefix("invalid value: ") {
        let field = located.unwrap_or_else(|| "request".to_owned());
        return request_error("invalid_value", field).value(rest.to_owned());
    }
    request_error(
        "invalid_request",
        located.unwrap_or_else(|| "request".to_owned()),
    )
    .detail(failure.to_owned())
}

fn backticked(text: &str) -> Vec<String> {
    text.split('`')
        .enumerate()
        .filter(|(index, _)| index % 2 == 1)
        .map(|(_, name)| name.to_owned())
        .collect()
}

#[derive(Debug, Clone)]
enum PathSegment {
    Key(String),
    Index(usize),
}

#[derive(Debug, Default)]
struct PathTracker {
    stack: Vec<PathSegment>,
}

impl PathTracker {
    fn with_prefix(prefix: &[PathSegment]) -> RefCell<Self> {
        RefCell::new(Self {
            stack: prefix.to_vec(),
        })
    }

    fn format_path(&self) -> String {
        format_segments(&self.stack)
    }
}

fn format_segments(segments: &[PathSegment]) -> String {
    let mut out = String::new();
    for seg in segments {
        match seg {
            PathSegment::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(key);
            }
            PathSegment::Index(idx) => {
                out.push('[');
                out.push_str(&idx.to_string());
                out.push(']');
            }
        }
    }
    out
}

/// Zero-dependency path-tracking `serde::Deserializer` over `&serde_json::Value`.
///
/// Records exact `Key("...")` and `Index(i)` path segments while deserializing concrete typed
/// parameter structs, keeping the failing segment on the stack whenever deserialization returns
/// `Err(...)`.
struct TrackedValue<'de, 's> {
    value: &'de Value,
    tracker: &'s RefCell<PathTracker>,
}

impl<'de, 's> TrackedValue<'de, 's> {
    fn new(value: &'de Value, tracker: &'s RefCell<PathTracker>) -> Self {
        Self { value, tracker }
    }
}

macro_rules! delegate_tracked_leaf {
    ($method:ident) => {
        fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
        where
            V: Visitor<'de>,
        {
            self.value.$method(visitor)
        }
    };
}

impl<'de, 's> Deserializer<'de> for TrackedValue<'de, 's> {
    type Error = serde_json::Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess::new(items, self.tracker)),
            Value::Object(map) => visitor.visit_map(TrackedMapAccess::new(map, self.tracker)),
            _ => self.value.deserialize_any(visitor),
        }
    }

    delegate_tracked_leaf!(deserialize_bool);
    delegate_tracked_leaf!(deserialize_i8);
    delegate_tracked_leaf!(deserialize_i16);
    delegate_tracked_leaf!(deserialize_i32);
    delegate_tracked_leaf!(deserialize_i64);
    delegate_tracked_leaf!(deserialize_u8);
    delegate_tracked_leaf!(deserialize_u16);
    delegate_tracked_leaf!(deserialize_u32);
    delegate_tracked_leaf!(deserialize_u64);
    delegate_tracked_leaf!(deserialize_f32);
    delegate_tracked_leaf!(deserialize_f64);
    delegate_tracked_leaf!(deserialize_char);
    delegate_tracked_leaf!(deserialize_str);
    delegate_tracked_leaf!(deserialize_string);
    delegate_tracked_leaf!(deserialize_bytes);
    delegate_tracked_leaf!(deserialize_byte_buf);
    delegate_tracked_leaf!(deserialize_unit);
    delegate_tracked_leaf!(deserialize_identifier);
    delegate_tracked_leaf!(deserialize_ignored_any);

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Null => visitor.visit_none(),
            _ => visitor.visit_some(self),
        }
    }

    fn deserialize_unit_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.value.deserialize_unit_struct(name, visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess::new(items, self.tracker)),
            _ => self.value.deserialize_seq(visitor),
        }
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess::new(items, self.tracker)),
            _ => self.value.deserialize_tuple(len, visitor),
        }
    }

    fn deserialize_tuple_struct<V>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Array(items) => visitor.visit_seq(TrackedSeqAccess::new(items, self.tracker)),
            _ => self.value.deserialize_tuple_struct(name, len, visitor),
        }
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Object(map) => visitor.visit_map(TrackedMapAccess::new(map, self.tracker)),
            _ => self.value.deserialize_map(visitor),
        }
    }

    fn deserialize_struct<V>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Object(map) => visitor.visit_map(TrackedMapAccess::new(map, self.tracker)),
            _ => self.value.deserialize_struct(name, fields, visitor),
        }
    }

    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        match self.value {
            Value::Object(map) if map.len() == 1 => {
                let (variant, payload) = map.iter().next().expect("checked len == 1");
                visitor.visit_enum(TrackedEnumAccess {
                    variant: variant.as_str(),
                    payload,
                    tracker: self.tracker,
                })
            }
            _ => self.value.deserialize_enum(name, variants, visitor),
        }
    }
}

struct TrackedSeqAccess<'de, 's> {
    iter: std::iter::Enumerate<std::slice::Iter<'de, Value>>,
    tracker: &'s RefCell<PathTracker>,
}

impl<'de, 's> TrackedSeqAccess<'de, 's> {
    fn new(items: &'de [Value], tracker: &'s RefCell<PathTracker>) -> Self {
        Self {
            iter: items.iter().enumerate(),
            tracker,
        }
    }
}

impl<'de, 's> SeqAccess<'de> for TrackedSeqAccess<'de, 's> {
    type Error = serde_json::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        let Some((idx, elem)) = self.iter.next() else {
            return Ok(None);
        };
        self.tracker
            .borrow_mut()
            .stack
            .push(PathSegment::Index(idx));
        let res = seed.deserialize(TrackedValue::new(elem, self.tracker));
        if res.is_ok() {
            self.tracker.borrow_mut().stack.pop();
        }
        res.map(Some)
    }
}

struct TrackedMapAccess<'de, 's> {
    iter: serde_json::map::Iter<'de>,
    current_value: Option<&'de Value>,
    key_pushed: bool,
    tracker: &'s RefCell<PathTracker>,
}

impl<'de, 's> TrackedMapAccess<'de, 's> {
    fn new(map: &'de serde_json::Map<String, Value>, tracker: &'s RefCell<PathTracker>) -> Self {
        Self {
            iter: map.iter(),
            current_value: None,
            key_pushed: false,
            tracker,
        }
    }
}

impl<'de, 's> MapAccess<'de> for TrackedMapAccess<'de, 's> {
    type Error = serde_json::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        if self.key_pushed {
            self.tracker.borrow_mut().stack.pop();
            self.key_pushed = false;
        }
        let Some((key, value)) = self.iter.next() else {
            return Ok(None);
        };
        self.tracker
            .borrow_mut()
            .stack
            .push(PathSegment::Key(key.clone()));
        self.key_pushed = true;
        self.current_value = Some(value);
        seed.deserialize(IntoDeserializer::<serde_json::Error>::into_deserializer(
            key.as_str(),
        ))
        .map(Some)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let value = self
            .current_value
            .take()
            .expect("next_value_seed called after next_key_seed");
        let res = seed.deserialize(TrackedValue::new(value, self.tracker));
        if res.is_ok() && self.key_pushed {
            self.tracker.borrow_mut().stack.pop();
            self.key_pushed = false;
        }
        res
    }
}

struct TrackedEnumAccess<'de, 's> {
    variant: &'de str,
    payload: &'de Value,
    tracker: &'s RefCell<PathTracker>,
}

impl<'de, 's> EnumAccess<'de> for TrackedEnumAccess<'de, 's> {
    type Error = serde_json::Error;
    type Variant = TrackedVariantAccess<'de, 's>;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        self.tracker
            .borrow_mut()
            .stack
            .push(PathSegment::Key(self.variant.to_owned()));
        let val = seed.deserialize(IntoDeserializer::<serde_json::Error>::into_deserializer(
            self.variant,
        ))?;
        Ok((
            val,
            TrackedVariantAccess {
                payload: self.payload,
                tracker: self.tracker,
            },
        ))
    }
}

struct TrackedVariantAccess<'de, 's> {
    payload: &'de Value,
    tracker: &'s RefCell<PathTracker>,
}

impl<'de, 's> VariantAccess<'de> for TrackedVariantAccess<'de, 's> {
    type Error = serde_json::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        let res = <()>::deserialize(self.payload);
        if res.is_ok() {
            self.tracker.borrow_mut().stack.pop();
        }
        res
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        let res = seed.deserialize(TrackedValue::new(self.payload, self.tracker));
        if res.is_ok() {
            self.tracker.borrow_mut().stack.pop();
        }
        res
    }

    fn tuple_variant<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let res = TrackedValue::new(self.payload, self.tracker).deserialize_tuple(len, visitor);
        if res.is_ok() {
            self.tracker.borrow_mut().stack.pop();
        }
        res
    }

    fn struct_variant<V>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let res =
            TrackedValue::new(self.payload, self.tracker).deserialize_struct("", fields, visitor);
        if res.is_ok() {
            self.tracker.borrow_mut().stack.pop();
        }
        res
    }
}

fn deserialize_tracked<T>(value: &Value, prefix: &[PathSegment]) -> Result<T, String>
where
    T: for<'de> Deserialize<'de>,
{
    let tracker = PathTracker::with_prefix(prefix);
    T::deserialize(TrackedValue::new(value, &tracker)).map_err(|err| {
        let msg = err.to_string();
        let mut path = tracker.borrow().format_path();
        if msg.starts_with("missing field ")
            && let Some(missing) = backticked(&msg).first()
        {
            if path.is_empty() {
                path = missing.clone();
            } else {
                path.push('.');
                path.push_str(missing);
            }
        }
        path
    })
}

fn check_field<T>(value: &Value, prefix: &[PathSegment], key: &str) -> Option<String>
where
    T: for<'de> Deserialize<'de>,
{
    let mut segs = prefix.to_vec();
    segs.push(PathSegment::Key(key.to_owned()));
    deserialize_tracked::<T>(value, &segs).err()
}

fn locate_parse_failure(tool: &str, args: &Value) -> Option<String> {
    match tool {
        "discover" => locate_discover_error_path(args),
        "observe" => locate_observe_error_path(args),
        _ => None,
    }
}

fn locate_discover_error_path(args: &Value) -> Option<String> {
    let Some(top) = args.as_object() else {
        return Some("request".to_owned());
    };
    if top.contains_key("workspace") && top.contains_key("directory") {
        return Some("workspace".to_owned());
    }
    // Check explicit fields in map iteration order, matching serde's `#[serde(flatten)]` visit
    // order before missing-field checks and leftover pagination/unknown-field validation.
    for (key, value) in top {
        match key.as_str() {
            "allow_stale_snapshot" | "include_coverage" => {
                if let Some(path) = check_field::<Option<bool>>(value, &[], key) {
                    return Some(path);
                }
            }
            "workspace" | "directory" => {
                if let Some(path) = check_field::<String>(value, &[], key) {
                    return Some(path);
                }
            }
            "request" => {
                if let Some(path) = locate_discover_request_error_path(value) {
                    return Some(path);
                }
            }
            _ => {}
        }
    }
    if !top.contains_key("workspace") && !top.contains_key("directory") {
        return Some("workspace".to_owned());
    }
    if !top.contains_key("request") {
        return Some("request".to_owned());
    }
    for (key, value) in top {
        match key.as_str() {
            "limit" | "offset" => {
                if let Some(path) = check_field::<Option<usize>>(value, &[], key) {
                    return Some(path);
                }
            }
            "summary" => {
                if let Some(path) = check_field::<Option<bool>>(value, &[], key) {
                    return Some(path);
                }
            }
            "cursor" => {
                if let Some(path) = check_field::<Option<String>>(value, &[], key) {
                    return Some(path);
                }
            }
            key if !DISCOVER_TOP_LEVEL.contains(&key) && key != "directory" => {
                return Some(key.to_owned());
            }
            _ => {}
        }
    }
    None
}

fn locate_discover_request_error_path(request: &Value) -> Option<String> {
    let Some(req_obj) = request.as_object() else {
        return Some("request".to_owned());
    };
    for key in req_obj.keys() {
        if !matches!(key.as_str(), "mode" | "params") {
            return Some(format!("request.{key}"));
        }
    }
    let Some(mode_val) = req_obj.get("mode") else {
        return Some("request.mode".to_owned());
    };
    let Some(mode) = mode_val.as_str() else {
        return Some("request.mode".to_owned());
    };
    if !DISCOVER_MODES.contains(&mode) {
        return Some("request.mode".to_owned());
    }
    let Some(params_val) = req_obj.get("params") else {
        return Some("request.params".to_owned());
    };
    let prefix = [
        PathSegment::Key("request".to_owned()),
        PathSegment::Key("params".to_owned()),
    ];
    let result = match mode {
        "workspace_overview" => {
            deserialize_tracked::<WorkspaceOverviewParams>(params_val, &prefix).map(|_| ())
        }
        "lookup" => deserialize_tracked::<LookupParams>(params_val, &prefix).map(|_| ()),
        "by_content" => deserialize_tracked::<ByContentParams>(params_val, &prefix).map(|_| ()),
        "similar_to" => deserialize_tracked::<SimilarToParams>(params_val, &prefix).map(|_| ()),
        "cluster" => deserialize_tracked::<ClusterParams>(params_val, &prefix).map(|_| ()),
        "by_signature" => deserialize_tracked::<BySignatureParams>(params_val, &prefix).map(|_| ()),
        "by_attribute" => deserialize_tracked::<ByAttributeParams>(params_val, &prefix).map(|_| ()),
        "structural" => deserialize_tracked::<StructuralParams>(params_val, &prefix).map(|_| ()),
        "structural_summary" => {
            deserialize_tracked::<StructuralSummaryParams>(params_val, &prefix).map(|_| ())
        }
        "list_contents" => {
            deserialize_tracked::<ListContentsParams>(params_val, &prefix).map(|_| ())
        }
        _ => return Some("request.mode".to_owned()),
    };
    result.err()
}

fn locate_observe_error_path(args: &Value) -> Option<String> {
    let Some(top) = args.as_object() else {
        return Some("request".to_owned());
    };
    for key in top.keys() {
        if !matches!(key.as_str(), "workspace" | "directory" | "request") {
            return Some(key.clone());
        }
    }
    let top_ws = top.get("workspace");
    let top_dir = top.get("directory");
    let top_root = match (top_ws, top_dir) {
        (Some(_), Some(_)) => return Some("workspace".to_owned()),
        (Some(value), None) => {
            if let Some(path) = check_field::<String>(value, &[], "workspace") {
                return Some(path);
            }
            value.as_str()
        }
        (None, Some(value)) => {
            if let Some(path) = check_field::<String>(value, &[], "directory") {
                return Some(path);
            }
            value.as_str()
        }
        (None, None) => None,
    };
    let Some(req_val) = top.get("request") else {
        return Some("request".to_owned());
    };
    let nested_dir = req_val
        .as_object()
        .and_then(|req| req.get("params"))
        .and_then(Value::as_object)
        .and_then(|params| params.get("directory"));
    let legacy_nested_dir = match (top_root, nested_dir) {
        (Some(top_str), Some(nested_val)) => {
            if nested_val.as_str().is_some_and(|nested| nested != top_str) {
                return Some("request.params.directory".to_owned());
            }
            return Some("workspace".to_owned());
        }
        (Some(_), None) => false,
        (None, Some(nested_val)) => {
            let prefix = [
                PathSegment::Key("request".to_owned()),
                PathSegment::Key("params".to_owned()),
            ];
            if let Some(path) = check_field::<String>(nested_val, &prefix, "directory") {
                return Some(path);
            }
            true
        }
        (None, None) => return Some("workspace".to_owned()),
    };

    let Some(req_obj) = req_val.as_object() else {
        return Some("request".to_owned());
    };
    for key in req_obj.keys() {
        if !matches!(key.as_str(), "lens" | "params") {
            return Some(format!("request.{key}"));
        }
    }
    let Some(lens_val) = req_obj.get("lens") else {
        return Some("request.lens".to_owned());
    };
    let Some(lens) = lens_val.as_str() else {
        return Some("request.lens".to_owned());
    };
    if !OBSERVE_LENSES.contains(&lens) {
        return Some("request.lens".to_owned());
    }
    let Some(params_val) = req_obj.get("params") else {
        return Some("request.params".to_owned());
    };
    let Some(params_obj) = params_val.as_object() else {
        return Some("request.params".to_owned());
    };
    locate_observe_lens_params_error_path(lens, params_obj, legacy_nested_dir)
}

fn locate_observe_lens_params_error_path(
    lens: &str,
    params: &serde_json::Map<String, Value>,
    ignore_directory: bool,
) -> Option<String> {
    let prefix = [
        PathSegment::Key("request".to_owned()),
        PathSegment::Key("params".to_owned()),
    ];
    let mut unknown: Option<String> = None;

    for (key, value) in params {
        if ignore_directory && key == "directory" {
            continue;
        }
        let field_err = match (lens, key.as_str()) {
            // Common NavigationTargetParams fields
            (_, "qualified_name" | "file" | "node_id") => {
                check_field::<Option<String>>(value, &prefix, key)
            }
            (_, "byte_start" | "byte_end" | "line_start" | "line_end") => {
                check_field::<Option<u32>>(value, &prefix, key)
            }
            // Common ReadViewOptionsParams fields
            (_, "include_target_kinds") => check_field::<Option<Vec<String>>>(value, &prefix, key),
            (_, "known_map_pane_key") => check_field::<Option<String>>(value, &prefix, key),
            (_, "detail") => check_field::<Option<ReadViewDetailParam>>(value, &prefix, key),
            (
                _,
                "include_map_pane" | "include_exports" | "include_siblings" | "include_call_trees"
                | "include_coverage" | "include_tests" | "include_examples" | "debug",
            ) => check_field::<Option<bool>>(value, &prefix, key),
            (_, "exports_limit" | "neighbor_limit" | "trail_limit" | "callsite_limit") => {
                check_field::<Option<usize>>(value, &prefix, key)
            }
            (_, "body_line_limit") => check_field::<Option<u32>>(value, &prefix, key),
            (_, "ids") => check_field::<Option<ReadViewIdStyleParam>>(value, &prefix, key),
            // Common per-lens controls
            (_, "budget") => check_field::<Option<usize>>(value, &prefix, key),
            (_, "allow_stale_snapshot") => check_field::<Option<bool>>(value, &prefix, key),
            // goto
            ("goto", "exports_consumer") => check_field::<Option<String>>(value, &prefix, key),
            ("goto", "exports_kind") => {
                check_field::<Option<ExportsKindParam>>(value, &prefix, key)
            }
            // zoom
            ("zoom", "direction") => check_field::<ZoomDirectionParam>(value, &prefix, key),
            // show_body
            ("show_body", "cursor") => check_field::<Option<String>>(value, &prefix, key),
            ("show_body", "line_offset" | "line_limit") => {
                check_field::<Option<u32>>(value, &prefix, key)
            }
            // show_callers
            ("show_callers", "depth" | "offset" | "limit") => {
                check_field::<Option<u32>>(value, &prefix, key)
            }
            ("show_callers", "cursor" | "caller_crate") => {
                check_field::<Option<String>>(value, &prefix, key)
            }
            ("show_callers", "list") => check_field::<Option<CallListParam>>(value, &prefix, key),
            ("show_callers", "caller_target_kinds" | "callee_target_kinds") => {
                check_field::<Option<Vec<CrateTargetKind>>>(value, &prefix, key)
            }
            ("show_callers", "include_references") => {
                check_field::<Option<bool>>(value, &prefix, key)
            }
            // follow_trail
            ("follow_trail", "steps") => locate_trail_steps_error_path(value, &prefix),
            ("follow_trail", "cursor") => check_field::<Option<String>>(value, &prefix, key),
            ("follow_trail", "offset" | "limit") => check_field::<Option<u32>>(value, &prefix, key),
            // Unknown field: defer until after known/required checks match serde's flatten order.
            _ => {
                if unknown.is_none() {
                    unknown = Some(format!("request.params.{key}"));
                }
                None
            }
        };
        if let Some(path) = field_err {
            return Some(path);
        }
    }

    if lens == "zoom" && !params.contains_key("direction") {
        return Some("request.params.direction".to_owned());
    }
    unknown
}

fn locate_trail_steps_error_path(steps: &Value, prefix: &[PathSegment]) -> Option<String> {
    let mut steps_prefix = prefix.to_vec();
    steps_prefix.push(PathSegment::Key("steps".to_owned()));
    let Some(items) = steps.as_array() else {
        return Some(format_segments(&steps_prefix));
    };
    for (idx, item) in items.iter().enumerate() {
        let mut item_prefix = steps_prefix.clone();
        item_prefix.push(PathSegment::Index(idx));
        let Some(step_obj) = item.as_object() else {
            return Some(format_segments(&item_prefix));
        };
        let Some(step_val) = step_obj.get("step") else {
            item_prefix.push(PathSegment::Key("step".to_owned()));
            return Some(format_segments(&item_prefix));
        };
        let Some(step_name) = step_val.as_str() else {
            item_prefix.push(PathSegment::Key("step".to_owned()));
            return Some(format_segments(&item_prefix));
        };
        match step_name {
            "goto" => {
                // `TrailStepParam` does not set `deny_unknown_fields`, so validate only the
                // flattened `NavigationTargetParams` fields on a `goto` step.
                for (key, value) in step_obj {
                    let err = match key.as_str() {
                        "qualified_name" | "file" | "node_id" => {
                            check_field::<Option<String>>(value, &item_prefix, key)
                        }
                        "byte_start" | "byte_end" | "line_start" | "line_end" => {
                            check_field::<Option<u32>>(value, &item_prefix, key)
                        }
                        _ => None,
                    };
                    if let Some(path) = err {
                        return Some(path);
                    }
                }
            }
            "zoom_in" | "zoom_out" | "show_body" => {}
            "show_callers" => {
                let Some(depth_val) = step_obj.get("depth") else {
                    item_prefix.push(PathSegment::Key("depth".to_owned()));
                    return Some(format_segments(&item_prefix));
                };
                if let Some(path) = check_field::<u32>(depth_val, &item_prefix, "depth") {
                    return Some(path);
                }
                if let Some(trees_val) = step_obj.get("include_call_trees")
                    && let Some(path) =
                        check_field::<Option<bool>>(trees_val, &item_prefix, "include_call_trees")
                {
                    return Some(path);
                }
            }
            "follow_trail" => {
                let Some(kind_val) = step_obj.get("kind") else {
                    item_prefix.push(PathSegment::Key("kind".to_owned()));
                    return Some(format_segments(&item_prefix));
                };
                if let Some(path) = check_field::<TrailKindParam>(kind_val, &item_prefix, "kind") {
                    return Some(path);
                }
                if let Some(group_val) = step_obj.get("group_by_module")
                    && let Some(path) =
                        check_field::<Option<bool>>(group_val, &item_prefix, "group_by_module")
                {
                    return Some(path);
                }
            }
            _ => {
                item_prefix.push(PathSegment::Key("step".to_owned()));
                return Some(format_segments(&item_prefix));
            }
        }
    }
    None
}

fn default_missing_path(tool: &str, args: &Value, name: &str) -> String {
    let top_level = if tool == "discover" {
        DISCOVER_TOP_LEVEL.contains(&name)
    } else {
        matches!(name, "workspace" | "request")
    };
    if top_level {
        name.to_owned()
    } else if matches!(name, "mode" | "lens" | "params") {
        format!("request.{name}")
    } else if args.pointer("/request/params").is_some() {
        format!("request.params.{name}")
    } else {
        name.to_owned()
    }
}

fn object_at_mut<'a>(
    value: &'a mut Value,
    path: &str,
) -> Option<&'a mut serde_json::Map<String, Value>> {
    let pointer = pointer_of(path)?;
    value.pointer_mut(&pointer)?.as_object_mut()
}

fn pointer_of(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some(String::new());
    }
    let mut pointer = String::new();
    for part in path.split('.') {
        let (name, indexes) = match part.find('[') {
            Some(at) => (&part[..at], &part[at..]),
            None => (part, ""),
        };
        if !name.is_empty() {
            pointer.push('/');
            pointer.push_str(&name.replace('~', "~0").replace('/', "~1"));
        }
        for index in indexes.split(['[', ']']).filter(|index| !index.is_empty()) {
            pointer.push('/');
            pointer.push_str(index);
        }
    }
    Some(pointer)
}

fn without_field(args: &Value, path: &str) -> Option<serde_json::Map<String, Value>> {
    let mut copy = args.clone();
    let (parent, leaf) = match path.rsplit_once('.') {
        Some((parent, leaf)) => (parent, leaf),
        None => ("", path),
    };
    object_at_mut(&mut copy, parent)?.remove(leaf)?;
    match copy {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

fn has_top_level_workspace(value: &Value) -> bool {
    value.get("workspace").is_some() || value.get("directory").is_some()
}

fn observe_request_params<'a>(
    guide: &VerbGuide,
    value: &'a Value,
) -> Option<&'a serde_json::Map<String, Value>> {
    (guide.verb == "observe")
        .then(|| {
            value
                .get("request")
                .and_then(|req| req.get("params"))
                .and_then(Value::as_object)
        })
        .flatten()
}

fn has_legacy_observe_directory(guide: &VerbGuide, value: &Value) -> bool {
    observe_request_params(guide, value).is_some_and(|params| params.contains_key("directory"))
}

fn has_observe_nested_workspace(guide: &VerbGuide, value: &Value) -> bool {
    observe_request_params(guide, value).is_some_and(|params| params.contains_key("workspace"))
}

fn is_misplaced_top_level_key(guide: &VerbGuide, key: &str) -> bool {
    (guide.top_level_fields.contains(&key) && key != "request") || key == "directory"
}

fn has_multiple_workspace_roots(guide: &VerbGuide, value: &Value) -> bool {
    let root_count = |obj: &serde_json::Map<String, Value>| {
        usize::from(obj.contains_key("workspace")) + usize::from(obj.contains_key("directory"))
    };
    let top_count = value.as_object().map_or(0, root_count);
    let wrapped_count = value
        .get("request")
        .and_then(Value::as_object)
        .map_or(0, root_count);
    let nested_count = observe_request_params(guide, value).map_or(0, root_count);
    top_count + wrapped_count + nested_count > 1
}

fn collect_guidance_hints(
    guide: &VerbGuide,
    value: &Value,
    error: &serde_json::Error,
) -> (Vec<String>, bool) {
    let top_keys = object_keys(value);
    let mut hints: Vec<String> = Vec::new();
    let mut wrapper_issue = false;
    let mut deep_selector: Option<String> = None;

    match value.get("request") {
        None => {
            wrapper_issue = true;
            hints.push(format!(
                "missing `request`: got keys [{}] at top level; expected {}",
                fmt_keys(&top_keys),
                guide.wrapper,
            ));
            let misplaced = [guide.selector, guide.other_selector, "params"]
                .iter()
                .filter(|key| value.get(**key).is_some())
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>();
            if !misplaced.is_empty() {
                hints.push(format!(
                    "found top-level {}: nest the {} selector and its params under `request`",
                    misplaced.join(", "),
                    guide.verb,
                ));
            }
        }
        Some(request) => match request.as_object() {
            None => {
                wrapper_issue = true;
                hints.push(format!(
                    "`request` must be an object {{\"{}\": ..., \"params\": {{...}}}}, got {}",
                    guide.selector,
                    json_type_name(request),
                ));
            }
            Some(request_obj) => match request_obj.get(guide.selector) {
                None => {
                    wrapper_issue = true;
                    if request_obj.contains_key(guide.other_selector) {
                        hints.push(format!(
                            "`{}` is the {} selector; {} uses `request.{}` (one of [{}])",
                            guide.other_selector,
                            guide.other_verb,
                            guide.verb,
                            guide.selector,
                            guide.variants.join(", "),
                        ));
                    } else {
                        let request_keys = request_obj.keys().cloned().collect::<Vec<_>>();
                        hints.push(format!(
                            "missing `request.{}`: got request keys [{}]; valid {}: [{}]",
                            guide.selector,
                            fmt_keys(&request_keys),
                            guide.selector_plural,
                            guide.variants.join(", "),
                        ));
                    }
                }
                Some(Value::String(name)) if !guide.variants.contains(&name.as_str()) => {
                    wrapper_issue = true;
                    hints.push(format!(
                        "unknown {} `{name}`; valid {}: [{}]",
                        guide.selector,
                        guide.selector_plural,
                        guide.variants.join(", "),
                    ));
                }
                Some(Value::String(name)) => {
                    let has_params = request_obj.contains_key("params");
                    let (misplaced_top, other_extra): (Vec<_>, Vec<_>) = request_obj
                        .keys()
                        .filter(|key| key.as_str() != guide.selector && key.as_str() != "params")
                        .partition(|key| is_misplaced_top_level_key(guide, key));
                    let tick = |keys: &[&String]| {
                        keys.iter()
                            .map(|key| format!("`{key}`"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    if !has_params {
                        wrapper_issue = true;
                        hints.push(format!(
                            "missing `request.params`: arguments for {} `{name}` go in `request.params` (use {{}} when there are none)",
                            guide.selector,
                        ));
                    }
                    if !misplaced_top.is_empty() {
                        wrapper_issue = true;
                        hints.push(format!(
                            "move request-level {} to top level (beside `request`)",
                            tick(&misplaced_top),
                        ));
                    }
                    if !other_extra.is_empty() {
                        wrapper_issue = true;
                        hints.push(if has_params {
                            format!(
                                "`request` accepts only `{}` and `params`; move or remove request-level {}",
                                guide.selector,
                                tick(&other_extra),
                            )
                        } else {
                            format!(
                                "move request-level {} into `request.params`",
                                tick(&other_extra),
                            )
                        });
                    }
                    if has_params && misplaced_top.is_empty() && other_extra.is_empty() {
                        deep_selector = Some(name.clone());
                    }
                }
                Some(other) => {
                    wrapper_issue = true;
                    hints.push(format!(
                        "`request.{}` must be a string, got {}",
                        guide.selector,
                        json_type_name(other),
                    ));
                }
            },
        },
    }

    if guide.closed_top_level && value.get("request").is_some() {
        let unexpected = top_keys
            .iter()
            .filter(|key| {
                !guide.top_level_fields.contains(&key.as_str()) && key.as_str() != "directory"
            })
            .cloned()
            .collect::<Vec<_>>();
        if !unexpected.is_empty() {
            wrapper_issue = true;
            hints.push(format!(
                "unexpected top-level keys [{}]; {} accepts only [{}] at the top level",
                fmt_keys(&unexpected),
                guide.verb,
                guide.top_level_fields.join(", "),
            ));
        }
    }

    if has_multiple_workspace_roots(guide, value) {
        wrapper_issue = true;
        hints.push(
            "supply only one workspace root at top-level `workspace` (do not combine `workspace`/`directory` or pass both top-level and `request.params.directory`)"
                .to_string(),
        );
    } else if !has_top_level_workspace(value) && !has_legacy_observe_directory(guide, value) {
        wrapper_issue = true;
        hints.push(format!(
            "{} also requires top-level `workspace` (absolute workspace root)",
            guide.verb
        ));
    }

    if has_observe_nested_workspace(guide, value) {
        wrapper_issue = true;
        hints.push(
            "`workspace` belongs at the top level for observe, not inside `request.params`"
                .to_string(),
        );
    }

    // The failure is params-level only when nothing structural explains it.
    let params_level_failure = if !wrapper_issue {
        if let Some(name) = deep_selector {
            hints.push(format!(
                "check `request.params` for {} `{name}`",
                guide.selector
            ));
            // On-point slice 1 (proposal 7.7.4): a missing `scope` names what it must hold.
            if error.to_string().contains("missing field `scope`") {
                hints.push(
                    "`scope` is an object with `crate_name`: set `request.params.scope.crate_name` to a workspace crate, for example {\"scope\": {\"crate_name\": \"my_crate\"}}"
                        .to_string(),
                );
            }
            true
        } else {
            false
        }
    } else {
        false
    };

    let _ = (&top_keys, guide.variants);
    (hints, params_level_failure)
}

fn invalid_params_guidance(
    guide: &VerbGuide,
    value: &Value,
    error: &serde_json::Error,
) -> McpError {
    let (hints, params_level_failure) = collect_guidance_hints(guide, value, error);

    let mut message = format!("invalid {} parameters: {error}", guide.verb);
    for hint in &hints {
        message.push_str("; ");
        message.push_str(hint);
    }
    if !params_level_failure {
        message.push_str(". Example: ");
        message.push_str(guide.example);
    }

    // On-point slice 6b (report section 11, cut 12; review 16 I-17): `data` keeps the kind and one
    // working request (`example`). The wrapper (`expected`), the top-level keys and the list of
    // modes or lenses (`valid_selectors`) are in the message, and the router adds the field path
    // and the accepted values of the field that failed (`data.field`, `data.accepted`).
    let mut data = serde_json::json!({
        "kind": format!("invalid_{}_params", guide.verb),
        "example": serde_json::from_str::<Value>(guide.example)
            .expect("static example is valid JSON"),
    });
    // On-point slice 1 (proposal 7.1.7): the parse error is the start of `message`, so `data`
    // does not repeat it; and the normalized request comes only when it differs from the
    // request, where it is the fixed request.
    if let (Some(normalized_request), Some(obj)) =
        (normalized_request_echo(guide, value), data.as_object_mut())
        && normalized_request != *value
    {
        obj.insert("normalized_request".to_string(), normalized_request);
    }
    McpError::invalid_params(message, Some(data))
}

/// Reconstruct the caller's apparent request in the canonical wrapper without
/// attempting to deserialize or repair endpoint-specific params. Only a known
/// selector is enough to opt in: guessing across verbs or unknown variants
/// would make error guidance confidently wrong.
fn normalized_request_echo(guide: &VerbGuide, value: &Value) -> Option<Value> {
    let top = value.as_object()?;
    let wrapped = top.get("request").and_then(Value::as_object);

    if has_multiple_workspace_roots(guide, value) {
        return None;
    }

    if top.contains_key(guide.other_selector)
        || wrapped.is_some_and(|request| request.contains_key(guide.other_selector))
    {
        return None;
    }
    if let (Some(top_selector), Some(wrapped_selector)) = (
        top.get(guide.selector),
        wrapped.and_then(|request| request.get(guide.selector)),
    ) && top_selector != wrapped_selector
    {
        return None;
    }

    let selector = wrapped
        .and_then(|request| request.get(guide.selector))
        .or_else(|| top.get(guide.selector))?
        .as_str()?;
    if !guide.variants.contains(&selector) {
        return None;
    }

    let mut params = wrapped
        .and_then(|request| request.get("params"))
        .or_else(|| top.get("params"))
        .cloned()
        .unwrap_or_else(|| {
            let source = wrapped.unwrap_or(top);
            let mut params = serde_json::Map::new();
            for (key, value) in source {
                let is_request_field = key == guide.selector
                    || key == guide.other_selector
                    || key == "request"
                    || key == "params";
                let is_known_top_level = is_misplaced_top_level_key(guide, key);
                if !is_request_field && !is_known_top_level {
                    params.insert(key.clone(), value.clone());
                }
            }
            Value::Object(params)
        });

    let mut workspace = top
        .get("workspace")
        .or_else(|| top.get("directory"))
        .or_else(|| wrapped.and_then(|req| req.get("workspace").or_else(|| req.get("directory"))))
        .cloned();
    // Legacy `observe` placed `directory` (or `workspace`) inside `request.params`; lift it to
    // top-level `workspace` without overwriting an explicit top-level value.
    if guide.verb == "observe"
        && let Some(params_obj) = params.as_object_mut()
    {
        let nested = params_obj
            .remove("workspace")
            .or_else(|| params_obj.remove("directory"));
        if workspace.is_none() {
            workspace = nested;
        }
    }

    let mut request = serde_json::Map::new();
    request.insert(
        guide.selector.to_string(),
        Value::String(selector.to_string()),
    );
    request.insert("params".to_string(), params);

    let mut normalized = serde_json::Map::new();
    if let Some(workspace) = workspace {
        normalized.insert("workspace".to_string(), workspace);
    }
    for field in guide.top_level_fields {
        if *field == "request" || *field == "workspace" {
            continue;
        }
        let lifted = match (top.get(*field), wrapped.and_then(|req| req.get(*field))) {
            (Some(top_val), Some(req_val)) if top_val != req_val => return None,
            (Some(val), _) | (None, Some(val)) => Some(val),
            (None, None) => None,
        };
        if let Some(value) = lifted {
            normalized.insert((*field).to_string(), value.clone());
        }
    }
    normalized.insert("request".to_string(), Value::Object(request));

    Some(bound_echo_value(&Value::Object(normalized), 0))
}

/// Bound both shape and text because this value is derived from rejected,
/// caller-controlled input and is returned in the error payload.
fn bound_echo_value(value: &Value, depth: usize) -> Value {
    const MAX_DEPTH: usize = 6;
    const MAX_OBJECT_FIELDS: usize = 16;
    const MAX_ARRAY_ITEMS: usize = 8;
    const MAX_STRING_CHARS: usize = 256;
    const MAX_KEY_CHARS: usize = 96;

    if depth >= MAX_DEPTH {
        return Value::String("<nested value omitted>".to_string());
    }

    match value {
        Value::String(text) => Value::String(bound_text(text, MAX_STRING_CHARS)),
        Value::Array(items) => {
            let mut bounded = items
                .iter()
                .take(MAX_ARRAY_ITEMS)
                .map(|item| bound_echo_value(item, depth + 1))
                .collect::<Vec<_>>();
            if items.len() > MAX_ARRAY_ITEMS {
                bounded.push(Value::String(format!(
                    "<{} items omitted>",
                    items.len() - MAX_ARRAY_ITEMS
                )));
            }
            Value::Array(bounded)
        }
        Value::Object(object) => {
            let mut bounded = serde_json::Map::new();
            for (index, (key, value)) in object.iter().take(MAX_OBJECT_FIELDS).enumerate() {
                let mut key = bound_text(key, MAX_KEY_CHARS);
                if bounded.contains_key(&key) {
                    key.push_str(&format!("#{index}"));
                }
                bounded.insert(key, bound_echo_value(value, depth + 1));
            }
            if object.len() > MAX_OBJECT_FIELDS {
                let mut marker = "__omitted_fields__".to_string();
                if bounded.contains_key(&marker) {
                    marker.push('#');
                }
                bounded.insert(
                    marker,
                    Value::Number((object.len() - MAX_OBJECT_FIELDS).into()),
                );
            }
            Value::Object(bounded)
        }
        _ => value.clone(),
    }
}

fn bound_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut bounded = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        bounded.push('…');
    }
    bounded
}

fn object_keys(value: &Value) -> Vec<String> {
    value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default()
}

/// Render a bounded key list for message echoes.
fn fmt_keys(keys: &[String]) -> String {
    const MAX_ECHOED_KEYS: usize = 12;
    if keys.is_empty() {
        return "(none)".to_string();
    }
    let shown = keys
        .iter()
        .take(MAX_ECHOED_KEYS)
        .cloned()
        .collect::<Vec<_>>();
    let mut rendered = shown.join(", ");
    if keys.len() > MAX_ECHOED_KEYS {
        rendered.push_str(&format!(", … {} more", keys.len() - MAX_ECHOED_KEYS));
    }
    rendered
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
#[path = "../tests/guidance_params_tests.rs"]
mod tests;
