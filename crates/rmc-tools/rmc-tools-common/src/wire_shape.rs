//! Envelope version 2: shared wire types and envelope hoisting for `discover` and `observe`.
//!
//! Both tools construct native envelope-v2 DTOs directly (`StatusFacts`, `WirePage`, `RoleNode`,
//! snake_case serde adapters, and `source_visibility`) and finalize once through
//! `response::finalize_read_v2_result` + [`read_envelope`].

use std::collections::BTreeMap;

use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};

pub use rmc_tools_params_request::request_error::{
    DISCOVER_TOP_LEVEL, OBSERVE_TOP_LEVEL, request_field_path,
};

/// The version member of the read tools' envelope (`v: 2`, `rmc.canonical-envelope.v2`).
pub const ENVELOPE_V: u64 = 2;

/// The list that a page names when it sends no `list`: the discover rows, `data.candidates`.
pub const DEFAULT_PAGE_LIST: &str = "candidates";

/// The three facts that replace the legacy single `status` word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct StatusFacts {
    /// There is an answer at all: rows, a total, an aggregate, or a view. False for a miss, an
    /// estimate, a refused or skipped scan, and a setup refusal.
    ///
    /// Note: `{answered: false, complete: true, exhaustive: true}` proves `0` findings/matches
    /// (`page.total == 0`), including clean `structural` scans — not a tool failure.
    pub answered: bool,
    /// No known gap (an unproved declaration, an audit uncertainty, an unproved lens capability)
    /// can change the answer.
    pub complete: bool,
    /// The list holds every match: no cap, refusal, bounded window or missing index cut it.
    /// A page with `has_more` is still exhaustive: the rest is on the next pages.
    pub exhaustive: bool,
}

impl StatusFacts {
    /// The facts of a legacy status word.
    pub fn of_word(word: &str) -> Self {
        let facts = |answered, complete, exhaustive| Self {
            answered,
            complete,
            exhaustive,
        };
        match word {
            "ok" => facts(true, true, true),
            "incomplete" => facts(true, false, true),
            "partial" => facts(true, true, false),
            "empty" => facts(false, true, true),
            // `requires_setup`, `stale`, `busy`, `recovery_required`, `refused`: nothing was read.
            _ => facts(false, false, false),
        }
    }

    pub fn to_value(self) -> Value {
        json!({
            "answered": self.answered,
            "complete": self.complete,
            "exhaustive": self.exhaustive,
        })
    }
}

/// Complete 13-field envelope-v2 page contract shared by top-level `page` (discover & observe) and
/// cut sub-list `<list>_page` blocks (`callers_page`, `callees_page`, `neighbors_page`,
/// `exports_page`, `trail_page`, `lines_page`, `gaps_page`, `changed_files_page`,
/// `candidates_page`, `legacy_records_page`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct WirePage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_is_lower_bound: Option<bool>,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_step: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_by: Option<String>,
}

impl WirePage {
    /// Attach the comparator-verified sort order label for this page.
    pub fn with_order_by(mut self, order_by: impl Into<String>) -> Self {
        self.order_by = Some(order_by.into());
        self
    }

    /// Construct a top-level `discover` page from `ListMeta` and optional `next_cursor`, matching
    /// exact slice-6c omission rules:
    /// - omits `list` when `"candidates"` (`DEFAULT_PAGE_LIST`),
    /// - omits `offset` when `0`,
    /// - omits `limit` when `50` (`DEFAULT_LIST_LIMIT`), while preserving `limit: 0`,
    /// - forces `has_more: false` and omits `next_offset`/`next_cursor` when `returned == 0`,
    /// - serializes `total_is_lower_bound` and `summary` only when `true`.
    pub fn from_discover_list_meta(
        list: &str,
        meta: &crate::response::ListMeta,
        next_cursor: Option<String>,
    ) -> Self {
        let lower_bound = meta.total_is_lower_bound == Some(true);
        let has_more = meta.returned_match_count > 0
            && meta.has_more.unwrap_or(
                meta.offset + meta.returned_match_count < meta.total_match_count || lower_bound,
            );
        Self {
            list: (list != DEFAULT_PAGE_LIST).then(|| list.to_owned()),
            offset: (meta.offset != 0).then_some(meta.offset),
            limit: (meta.limit != crate::response::DEFAULT_LIST_LIMIT).then_some(meta.limit),
            returned: Some(meta.returned_match_count),
            total: Some(meta.total_match_count),
            total_is_lower_bound: lower_bound.then_some(true),
            has_more,
            next_offset: has_more.then_some(meta.offset + meta.returned_match_count),
            next_cursor: if has_more { next_cursor } else { None },
            summary: meta.summary.then_some(true),
            hint: None,
            next_step: None,
            order_by: meta.order_by.map(str::to_owned),
        }
    }

    /// Construct a top-level `observe` page (`callers`, `callees`, `trail`, `body_lines`),
    /// preserving explicit `limit` and omitting `offset: 0` and `list: "candidates"`.
    pub fn from_observe_pagination(
        list: &str,
        offset: usize,
        limit: Option<usize>,
        returned: usize,
        total: usize,
        has_more: bool,
        next_cursor: Option<String>,
    ) -> Self {
        let has_more = returned > 0 && has_more;
        Self {
            list: (list != DEFAULT_PAGE_LIST).then(|| list.to_owned()),
            offset: (offset != 0).then_some(offset),
            limit,
            returned: Some(returned),
            total: Some(total),
            total_is_lower_bound: None,
            has_more,
            next_offset: has_more.then_some(offset + returned),
            next_cursor: if has_more { next_cursor } else { None },
            summary: None,
            hint: None,
            next_step: None,
            order_by: None,
        }
    }

    /// Construct a cut-list `<list>_page` summary (`changed_files_page`, `gaps_page`,
    /// `candidates_page`, `lines_page`, `exports_page`, `legacy_records_page`).
    pub fn from_cut_list(returned: Option<usize>, total: Option<usize>, has_more: bool) -> Self {
        Self {
            returned,
            total,
            has_more,
            ..Self::default()
        }
    }

    /// Construct a windowed cut-list `<list>_page` (`callers_page`, `callees_page`,
    /// `neighbors_page`, `trail_page`, `exports_page`) with optional continuation `hint`/`next_step`.
    pub fn from_cut_window(
        offset: Option<usize>,
        limit: Option<usize>,
        returned: usize,
        total: Option<usize>,
        has_more: bool,
        hint: Option<String>,
        next_step: Option<Value>,
    ) -> Self {
        let next_offset = if has_more {
            offset.map(|o| o + returned)
        } else {
            None
        };
        Self {
            list: None,
            offset: offset.filter(|&o| o != 0),
            limit,
            returned: Some(returned),
            total,
            total_is_lower_bound: None,
            has_more,
            next_offset,
            next_cursor: None,
            summary: None,
            hint,
            next_step,
            order_by: None,
        }
    }
}

/// Canonical role-object node (`caller`, `callee`, `consumer`, `producer`, `enclosing_function`,
/// `enclosing_module`, `representative`, `sample_symbol`, `anchor`, `module`), preserving Cargo
/// `target_kind`/`target_kinds` where applicable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct RoleNode {
    pub qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_kinds: Option<Vec<String>>,
}

impl RoleNode {
    pub fn named(qualified_name: impl Into<String>) -> Self {
        Self {
            qualified_name: qualified_name.into(),
            id: None,
            node_kind: None,
            item_kind: None,
            target_kind: None,
            target_kinds: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_node_kind(mut self, node_kind: impl Into<String>) -> Self {
        self.node_kind = Some(node_kind.into());
        self
    }

    pub fn with_item_kind(mut self, item_kind: impl Into<String>) -> Self {
        self.item_kind = Some(item_kind.into());
        self
    }

    pub fn with_target_kind(mut self, target_kind: impl Into<String>) -> Self {
        self.target_kind = Some(target_kind.into());
        self
    }

    pub fn with_target_kinds(mut self, target_kinds: Vec<String>) -> Self {
        if !target_kinds.is_empty() {
            self.target_kinds = Some(target_kinds);
        }
        self
    }
}

/// Serialize a PascalCase domain enum (e.g. `NodeKind`, `ItemKind`, `SourceOriginKind`) as a
/// lower `snake_case` wire string without coupling `../rust-frontend` to MCP wire conventions.
pub fn serialize_snake_enum<T: Serialize, S: Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let raw = serde_json::to_value(value).map_err(serde::ser::Error::custom)?;
    match raw {
        Value::String(text) => serializer.serialize_str(&snake_name(&text)),
        other => other.serialize(serializer),
    }
}

/// Serialize an optional PascalCase domain enum as a lower `snake_case` wire string.
pub fn serialize_opt_snake_enum<T: Serialize, S: Serializer>(
    value: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(inner) => serialize_snake_enum(inner, serializer),
        None => serializer.serialize_none(),
    }
}

/// Serialize a string-keyed map with `snake_case` keys, rewriting `"crate_"` -> `"crate"`.
pub fn serialize_snake_map_keys<V: Serialize, S: Serializer>(
    map: &BTreeMap<String, V>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    let mut out = BTreeMap::new();
    for (key, value) in map {
        let mapped = if key == "crate_" {
            "crate".to_owned()
        } else {
            snake_name(key)
        };
        out.insert(mapped, value);
    }
    let mut ser_map = serializer.serialize_map(Some(out.len()))?;
    for (key, value) in out {
        ser_map.serialize_entry(&key, value)?;
    }
    ser_map.end()
}

/// Envelope v2 of a native `discover` or `observe` payload. The slots are hoisted by removal:
/// `v` ([`ENVELOPE_V`]); `status` (the payload's, else its `outcome`, else the facts of `ok`);
/// `focus` (omitted when `{scale: "item"}`); `data`, the rest of the payload; `diagnostics`, the
/// payload's then `extra`, left out when there are none; then `freshness`, `page`, `timings` and
/// `cost` when present.
pub fn read_envelope(payload: Value, extra: Vec<Value>) -> Value {
    let Value::Object(mut data) = payload else {
        return payload;
    };
    let mut diagnostics = match data.remove("diagnostics") {
        Some(Value::Array(values)) => values,
        Some(value) if !value.is_null() => vec![value],
        _ => Vec::new(),
    };
    diagnostics.extend(extra);
    let status = data
        .remove("status")
        .or_else(|| data.get("outcome").cloned())
        .unwrap_or_else(|| StatusFacts::of_word("ok").to_value());
    let focus = data
        .remove("focus")
        .filter(|focus| *focus != json!({ "scale": "item" }));
    let tail: Vec<(&str, Option<Value>)> = ["freshness", "page", "timings", "cost"]
        .into_iter()
        .map(|slot| (slot, data.remove(slot)))
        .collect();
    let mut envelope = Map::new();
    envelope.insert("v".to_owned(), Value::from(ENVELOPE_V));
    envelope.insert("status".to_owned(), status);
    if let Some(focus) = focus {
        envelope.insert("focus".to_owned(), focus);
    }
    envelope.insert("data".to_owned(), Value::Object(data));
    if !diagnostics.is_empty() {
        envelope.insert("diagnostics".to_owned(), Value::Array(diagnostics));
    }
    for (slot, value) in tail {
        if let Some(value) = value {
            envelope.insert(slot.to_owned(), value);
        }
    }
    Value::Object(envelope)
}

/// Remove every `null` object member of `value`, at every level. Array elements keep their place,
/// and empty arrays and objects stay.
pub fn drop_null_members(value: &mut Value) {
    drop_null_members_keeping(value, &[]);
}

/// Remove every `null` object member of `value`, except object key paths (and their subtrees)
/// listed in `kept` (array elements add nothing to the path). Array `null` elements and empty
/// containers stay.
pub fn drop_null_members_keeping(value: &mut Value, kept: &[&[&str]]) {
    enum Work<'a> {
        Visit(&'a mut Value),
        Enter(String, &'a mut Value),
        Pop,
    }
    let mut path = Vec::new();
    let mut stack = vec![Work::Visit(value)];
    while let Some(step) = stack.pop() {
        match step {
            Work::Pop => {
                path.pop();
            }
            Work::Enter(key, member) => {
                path.push(key);
                stack.push(Work::Pop);
                stack.push(Work::Visit(member));
            }
            Work::Visit(Value::Object(members)) => {
                members.retain(|key, member| !member.is_null() || is_kept_null(kept, &path, key));
                for (key, member) in members.iter_mut() {
                    if !is_kept_null(kept, &path, key) {
                        stack.push(Work::Enter(key.clone(), member));
                    }
                }
            }
            Work::Visit(Value::Array(items)) => {
                stack.extend(items.iter_mut().map(Work::Visit));
            }
            Work::Visit(_) => {}
        }
    }
}

fn is_kept_null(kept: &[&[&str]], path: &[String], key: &str) -> bool {
    kept.iter().any(|kept_path| {
        kept_path.len() == path.len() + 1
            && kept_path[..path.len()]
                .iter()
                .zip(path)
                .all(|(kept_key, segment)| kept_key == segment)
            && kept_path[path.len()] == key
    })
}

/// `AssocFunction` → `assoc_function`; `Item.Const` → `item.const`; a snake name stays.
pub fn snake_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    let mut previous_lower = false;
    for ch in name.chars() {
        if ch.is_ascii_uppercase() {
            if previous_lower {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
            previous_lower = false;
        } else {
            previous_lower = ch.is_ascii_lowercase() || ch.is_ascii_digit();
            out.push(ch);
        }
    }
    out
}

/// The source spelling of the resolved binding visibility `visibility` of a binding in
/// `from_module`: `pub`, `pub(crate)`, `pub(super)`, `pub(in crate::path)`, or `private`.
pub fn source_visibility(visibility: &str, from_module: &str) -> String {
    let Some(path) = visibility
        .strip_prefix("pub(in ")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return visibility.to_owned();
    };
    let path = path.trim();
    if path == from_module {
        return "private".to_owned();
    }
    let parent = from_module.rsplit_once("::").map(|(parent, _)| parent);
    if parent == Some(path) {
        return "pub(super)".to_owned();
    }
    let root = from_module.split("::").next().unwrap_or(from_module);
    if path == root {
        return "pub(crate)".to_owned();
    }
    match path.strip_prefix(&format!("{root}::")) {
        Some(rest) => format!("pub(in crate::{rest})"),
        None => visibility.to_owned(),
    }
}

#[cfg(test)]
#[path = "../tests/wire_shape_tests.rs"]
mod tests;
