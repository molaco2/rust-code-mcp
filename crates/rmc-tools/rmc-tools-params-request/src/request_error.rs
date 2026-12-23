//! Pure envelope-v2 `RequestError` builder and canonical request field-path helpers.
//!
//! Lowered from `rmc-tools-common` into `rmc-tools-params-request` so request-parsing
//! (`guidance_params::parse_discover_params_v2` / `parse_observe_params_v2`) and every read-tool
//! crate construct exact v2 `invalid_params` errors directly without post-hoc router scraping.

use rmcp::ErrorData as McpError;
use serde_json::{Map, Value, json};

/// The Cargo target kinds that every target-kind field takes.
pub const TARGET_KIND_VALUES: [&str; 7] =
    ["lib", "bin", "example", "test", "bench", "build", "unknown"];

/// The top-level keys of a `discover` request (its paging and coverage options sit next to
/// `request`); `observe` has only `workspace` and `request` there.
pub const DISCOVER_TOP_LEVEL: &[&str] = &[
    "workspace",
    "request",
    "cursor",
    "limit",
    "offset",
    "summary",
    "include_coverage",
    "allow_stale_snapshot",
];

/// The top-level keys of an `observe` request.
pub const OBSERVE_TOP_LEVEL: &[&str] = &["workspace", "request"];

/// A request field path in the one form: `request.params.<path>` (with `[i]` for an array
/// element), `request.mode` / `request.lens`, or a top-level key of `tool` (`workspace`, and for
/// discover `cursor`, `limit`, ...). A path that names a params member without the prefix
/// (`scope.crate_name`, `steps[0].depth`) gets it.
pub fn request_field_path(tool: &str, field: &str) -> String {
    let top_level = if tool == "discover" {
        DISCOVER_TOP_LEVEL
    } else {
        OBSERVE_TOP_LEVEL
    };
    let field = field.trim().trim_matches('`');
    if field.is_empty() {
        return "request".to_owned();
    }
    if field == "request" || field.starts_with("request.") || top_level.contains(&field) {
        return field.to_owned();
    }
    let field = field.strip_prefix("params.").unwrap_or(field);
    format!("request.params.{field}")
}

/// Whether `error` already carries the envelope-v2 structured error shape (`data.kind` and
/// `data.field` strings, without legacy `invalid_{discover,observe}_params` parse wrappers).
pub fn is_v2_error(error: &McpError) -> bool {
    let Some(data) = error.data.as_ref().and_then(Value::as_object) else {
        return false;
    };
    let Some(kind) = data.get("kind").and_then(Value::as_str) else {
        return false;
    };
    if matches!(kind, "invalid_discover_params" | "invalid_observe_params") {
        return false;
    }
    data.get("field")
        .and_then(Value::as_str)
        .is_some_and(|field| !field.is_empty())
}

/// A request error of one mistake, worded the one way of its kind.
#[derive(Debug, Clone, Default)]
pub struct RequestError {
    pub kind: &'static str,
    pub field: String,
    pub value: Option<Value>,
    pub accepted: Vec<String>,
    pub candidates: Vec<String>,
    /// What else the reader must know (the rule that the value breaks, the one valid move).
    pub detail: Option<String>,
    pub fix: Option<Value>,
}

impl RequestError {
    pub fn new(kind: &'static str, field: impl Into<String>) -> Self {
        Self {
            kind,
            field: field.into(),
            ..Self::default()
        }
    }

    pub fn value(mut self, value: impl Into<Value>) -> Self {
        self.value = Some(value.into());
        self
    }

    pub fn accepted<I, S>(mut self, accepted: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.accepted = accepted.into_iter().map(Into::into).collect();
        self
    }

    pub fn candidates<I, S>(mut self, candidates: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.candidates = candidates.into_iter().map(Into::into).collect();
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn fix(mut self, fix: Value) -> Self {
        self.fix = Some(fix);
        self
    }

    /// The one wording of this mistake.
    pub fn message(&self) -> String {
        let field = &self.field;
        let value = self.value.as_ref().map(value_text);
        let mut message = match (self.kind, value.as_deref()) {
            ("unknown_field", _) if !field.contains('.') => {
                format!("unknown top-level field `{field}`")
            }
            ("unknown_field", _) => format!("unknown field `{field}`"),
            ("missing_field", _) => format!("missing field `{field}`"),
            ("duplicate_field", _) => format!("duplicate field `{field}`"),
            ("unknown_value", Some(value)) => {
                format!("unknown value `{value}` for `{field}`")
            }
            ("invalid_type", Some(value)) => {
                format!("`{field}` has the wrong type: {value}")
            }
            ("conflicting_fields", _) if self.detail.is_some() => "conflicting fields".to_owned(),
            ("conflicting_fields", _) => format!("`{field}` conflicts with another field"),
            (kind, _) if kind.starts_with("cursor_") => kind.replace('_', " "),
            ("option_not_applicable", _) => format!("`{field}` does not apply to this request"),
            ("unresolved_name", Some(value)) => {
                format!("no node is named `{value}` (field `{field}`)")
            }
            ("unknown_crate", Some(value)) => {
                format!("no workspace crate is named `{value}` (field `{field}`)")
            }
            ("value_out_of_range", Some(value)) => {
                format!("`{field}` is out of range: {value}")
            }
            ("wrong_node_kind", Some(value)) => {
                format!("`{value}` in `{field}` is not the kind of node this field takes")
            }
            ("invalid_scale_move", _) => "invalid move".to_owned(),
            ("view_too_large", _) => format!("the view is larger than `{field}`"),
            ("wrong_node_kind", None) => "wrong kind of target".to_owned(),
            (_, Some(value)) => format!("invalid value `{value}` for `{field}`"),
            (_, None) => format!("invalid `{field}`"),
        };
        if let Some(detail) = &self.detail {
            message.push_str(": ");
            message.push_str(detail);
        }
        if !self.accepted.is_empty() {
            message.push_str("; accepted: ");
            message.push_str(&self.accepted.join(", "));
        }
        if !self.candidates.is_empty() {
            message.push_str("; it can mean: ");
            message.push_str(&self.candidates.join(", "));
        }
        message
    }

    /// The `data` object of the error.
    pub fn data(&self) -> Value {
        let mut data = Map::new();
        data.insert("kind".to_owned(), Value::from(self.kind));
        data.insert("field".to_owned(), Value::from(self.field.clone()));
        if let Some(value) = &self.value {
            data.insert("value".to_owned(), value.clone());
        }
        if !self.accepted.is_empty() {
            data.insert("accepted".to_owned(), json!(self.accepted));
        }
        if !self.candidates.is_empty() {
            data.insert("candidates".to_owned(), json!(self.candidates));
        }
        if let Some(fix) = &self.fix {
            data.insert("fix".to_owned(), fix.clone());
        }
        Value::Object(data)
    }

    pub fn into_error(self) -> McpError {
        McpError::invalid_params(self.message(), Some(self.data()))
    }
}

impl From<RequestError> for McpError {
    fn from(error: RequestError) -> Self {
        error.into_error()
    }
}

/// The request error of one mistake (a shorthand for [`RequestError::new`]).
pub fn request_error(kind: &'static str, field: impl Into<String>) -> RequestError {
    RequestError::new(kind, field)
}

/// `field` names `role`'s option, which does not apply to `got`: `applies` lists what it applies
/// to (`role recursion`, `roles dead_pub and unsafe`).
pub fn option_not_applicable(field: &str, applies: &str, got: &str) -> McpError {
    request_error("option_not_applicable", field)
        .detail(format!(
            "it applies only to {applies}; this request is {got}"
        ))
        .into_error()
}

/// Fields that cannot go together; the error names the first, the detail names them all:
/// "`a` and `b` are mutually exclusive; send one".
pub fn conflicting_fields(field: &str, others: &[&str], detail: &str) -> McpError {
    let mut names = vec![format!("`{field}`")];
    names.extend(others.iter().map(|other| format!("`{other}`")));
    let mut text = format!("{} are mutually exclusive; send one", names.join(" and "));
    if !detail.is_empty() {
        text.push_str(" (");
        text.push_str(detail);
        text.push(')');
    }
    request_error("conflicting_fields", field)
        .detail(text)
        .into_error()
}

/// A required field that the request does not set.
pub fn missing_field(field: &str, detail: &str) -> McpError {
    let error = request_error("missing_field", field);
    if detail.is_empty() {
        error.into_error()
    } else {
        error.detail(detail).into_error()
    }
}

pub(crate) fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}
