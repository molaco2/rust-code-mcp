//! Caller/callee and trail page requests and their stateless snapshot-bound cursors.

use super::body::{
    CURSOR_VERSION, GraphParts, body_cursor_error, decode_cursor, encode_cursor, next_step_request,
    reject_old_cursor,
};
use super::{
    RenderOptions, RenderedContextView, depth_zero_error, navigation_error, navigation_error_in,
    navigation_error_in_field, navigation_step, navigation_target, navigator, observe_read,
    parse_view_options, render, stale_navigation_refusal,
};
use crate::params::{
    CallListParam, CrateTargetKind, FollowTrailParams, NavigationTargetParams, ReadViewDetailParam,
    ReadViewIdStyleParam, ReadViewOptionsParams, ShowCallersParams, TrailStepParam,
};
use rmc_runtime::RuntimeState;
use rmcp::{ErrorData as McpError, model::CallToolResult};

const DEFAULT_LIST_PAGE_ITEMS: u32 = 50;
pub(super) const MAX_LIST_PAGE_ITEMS: u32 = 512;
const MAX_LIST_PAGE_BYTES: usize = 64 * 1024;
pub(super) const CALL_CURSOR_PREFIX: &str = "show-callers-v2";
const TRAIL_CURSOR_PREFIX: &str = "follow-trail-v3";
/// Cursor format version for `follow_trail` (`v3` after Track 6 multi-hop `callers` climbing;
/// `show-body-v2` and `show-callers-v2` remain on `CURSOR_VERSION = 2`).
const TRAIL_CURSOR_VERSION: u8 = 3;
/// The deepest call tree that `show_callers` builds: the view clamps a larger `depth`.
const MAX_CALL_DEPTH: u32 = 8;

/// The view options that a list cursor keeps (on-point slice 1, proposal 7.5, defect `0a 13-1`):
/// each field is the request value of the first page (`None`: not sent), so every page renders
/// the same way. `known_map_pane_key` is not kept: a later page may send the key that an earlier
/// page gave.
///
/// The struct is the one source of three lists: the cursor payload, the request fields that a
/// cursor conflicts with, and the restart request (`next_step`). So they cannot drift apart.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct PageViewKeep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_tests: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_examples: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    detail: Option<ReadViewDetailParam>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_map_pane: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_target_kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_exports: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exports_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    neighbor_limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_siblings: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body_line_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_coverage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ids: Option<ReadViewIdStyleParam>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    debug: Option<bool>,
}

impl PageViewKeep {
    fn from_params(params: &ReadViewOptionsParams) -> Self {
        Self {
            include_tests: params.include_tests,
            include_examples: params.include_examples,
            detail: params.detail,
            include_map_pane: params.include_map_pane,
            include_target_kinds: params.include_target_kinds.clone(),
            include_exports: params.include_exports,
            exports_limit: params.exports_limit,
            neighbor_limit: params.neighbor_limit,
            include_siblings: params.include_siblings,
            body_line_limit: params.body_line_limit,
            include_coverage: params.include_coverage,
            ids: params.ids,
            debug: params.debug,
        }
    }

    fn apply(&self, params: &mut ReadViewOptionsParams) {
        params.include_tests = self.include_tests;
        params.include_examples = self.include_examples;
        params.detail = self.detail;
        params.include_map_pane = self.include_map_pane;
        params.include_target_kinds = self.include_target_kinds.clone();
        params.include_exports = self.include_exports;
        params.exports_limit = self.exports_limit;
        params.neighbor_limit = self.neighbor_limit;
        params.include_siblings = self.include_siblings;
        params.body_line_limit = self.body_line_limit;
        params.include_coverage = self.include_coverage;
        params.ids = self.ids;
        params.debug = self.debug;
    }

    /// A value with every field set: its keys are the request fields that the struct keeps.
    fn every_field() -> Self {
        Self {
            include_tests: Some(true),
            include_examples: Some(true),
            detail: Some(ReadViewDetailParam::Compact),
            include_map_pane: Some(true),
            include_target_kinds: Some(Vec::new()),
            include_exports: Some(true),
            exports_limit: Some(1),
            neighbor_limit: Some(1),
            include_siblings: Some(true),
            body_line_limit: Some(1),
            include_coverage: Some(true),
            ids: Some(ReadViewIdStyleParam::Short),
            debug: Some(true),
        }
    }
}

/// What a `show_callers` cursor keeps besides its target, list, depth, limit, and position: the
/// filters of the call list and the view options of the first page (on-point slice 1, proposal
/// 7.5, defects `12 I-3`, `0a 12-11`, `14 I-17`). Before, the cursor dropped both kinds lists, and
/// the conflict list missed them and the role flags.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct CallListKeep {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caller_crate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_references: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caller_target_kinds: Option<Vec<CrateTargetKind>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    callee_target_kinds: Option<Vec<CrateTargetKind>>,
    #[serde(flatten)]
    view: PageViewKeep,
}

impl CallListKeep {
    fn from_params(params: &ShowCallersParams) -> Self {
        Self {
            caller_crate: params.caller_crate.clone(),
            include_references: params.include_references,
            caller_target_kinds: params.caller_target_kinds.clone(),
            callee_target_kinds: params.callee_target_kinds.clone(),
            view: PageViewKeep::from_params(&params.view_options),
        }
    }

    fn apply(&self, params: &mut ShowCallersParams) {
        params.caller_crate = self.caller_crate.clone();
        params.include_references = self.include_references;
        params.caller_target_kinds = self.caller_target_kinds.clone();
        params.callee_target_kinds = self.callee_target_kinds.clone();
        self.view.apply(&mut params.view_options);
    }

    fn every_field() -> Self {
        Self {
            caller_crate: Some(String::new()),
            include_references: Some(true),
            caller_target_kinds: Some(Vec::new()),
            callee_target_kinds: Some(Vec::new()),
            view: PageViewKeep::every_field(),
        }
    }
}

/// The request fields of a serialized keep struct (the keys that it sends).
fn field_names<T: serde::Serialize>(value: &T) -> Vec<String> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::Object(map)) => map.into_iter().map(|(key, _)| key).collect(),
        _ => Vec::new(),
    }
}

/// The request fields of a keep struct with their values, as request params.
fn field_values<T: serde::Serialize>(value: &T) -> serde_json::Map<String, serde_json::Value> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

/// The request fields that a restart request (the `next_step` of a stale cursor) takes from a
/// cursor payload of `lens`, besides its target: the list controls, and the fields of the keep
/// struct of the lens (proposal 7.5).
pub(super) fn restart_keys(lens: &str) -> Vec<String> {
    let (controls, kept): (&[&str], Vec<String>) = match lens {
        "show_body" => (&["line_limit"], Vec::new()),
        "show_callers" => (
            &["list", "depth", "limit"],
            field_names(&CallListKeep::every_field()),
        ),
        "follow_trail" => (
            &["steps", "limit"],
            field_names(&PageViewKeep::every_field()),
        ),
        _ => (&[], Vec::new()),
    };
    controls
        .iter()
        .map(|key| (*key).to_string())
        .chain(kept)
        .collect()
}

/// The refusal of request fields sent next to a cursor: `supplied` names them; the message names
/// every field that the cursor keeps (`kept`) and the ones that never go with a cursor
/// (`refused`).
fn cursor_conflict(lens: &str, supplied: &[String], kept: &[String], refused: &[&str]) -> McpError {
    McpError::invalid_params(
        format!(
            "cursor conflicts with {}: a {lens} cursor keeps the {} of its first page, and {} cannot go with it; send the cursor alone (budget, allow_stale_snapshot and known_map_pane_key may go with it), or call {lens} again without it",
            supplied.join(", "),
            kept.join(", "),
            refused.join(", "),
        ),
        Some(serde_json::json!({
            "kind": "cursor_conflict",
            "field": "request.params.cursor",
            "conflicts": supplied,
            "kept": kept,
        })),
    )
}

/// The request params of a navigation target, without its unset fields.
fn target_fields(target: &NavigationTargetParams) -> serde_json::Map<String, serde_json::Value> {
    let mut params = field_values(target);
    params.retain(|_, value| !value.is_null());
    params
}

/// A ready `observe` request of `lens` with `params`.
fn observe_request(
    workspace: &str,
    lens: &str,
    params: serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "tool": "observe",
        "arguments": {
            "workspace": workspace,
            "request": { "lens": lens, "params": params },
        },
    })
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct CallCursorPayload {
    version: u8,
    target: NavigationTargetParams,
    list: CallListParam,
    depth: u32,
    pub(super) graph_binding: String,
    #[serde(default)]
    pub(super) graph_parts: GraphParts,
    next_offset: u32,
    limit: u32,
    /// The filters and view options of the first page, so that each page reads the same list.
    #[serde(flatten)]
    keep: CallListKeep,
}

#[derive(Debug)]
pub(super) enum CallPageRequest {
    Legacy,
    Initial {
        target: NavigationTargetParams,
        list: CallListParam,
        depth: u32,
        offset: u32,
        limit: u32,
    },
    Continue(CallCursorPayload),
}

pub(super) fn target_supplied(target: &NavigationTargetParams) -> bool {
    target.qualified_name.is_some()
        || target.node_id.is_some()
        || target.file.is_some()
        || target.byte_start.is_some()
        || target.byte_end.is_some()
}

fn checked_list_limit(limit: Option<u32>) -> Result<u32, McpError> {
    let limit = limit.unwrap_or(DEFAULT_LIST_PAGE_ITEMS);
    if limit == 0 || limit > MAX_LIST_PAGE_ITEMS {
        return Err(body_cursor_error(
            "pagination_limit_invalid",
            "request.params.limit",
            &format!("limit must be between 1 and {MAX_LIST_PAGE_ITEMS}"),
        ));
    }
    Ok(limit)
}

/// The refusal of a list page that could not be rendered (`kind` from the page builder). An
/// offset past the end names the offset and the list size (on-point slice 1, proposal 7.7.8,
/// and the list half of defect `14 I-7`); an offset equal to the size gives an empty last page.
fn list_page_error(lens: &str, kind: &str, offset: u32, rows: Option<usize>) -> McpError {
    match (kind, rows) {
        ("item_offset_out_of_range", Some(rows)) => body_cursor_error(
            kind,
            "request.params.offset",
            &format!(
                "offset {offset} is past the end of the {lens} list: it has {rows} rows, so offset is 0 to {rows}"
            ),
        ),
        ("item_offset_out_of_range", None) => body_cursor_error(
            kind,
            "request.params.offset",
            &format!("{lens} page could not be rendered"),
        ),
        _ => body_cursor_error(
            kind,
            "request",
            &format!("{lens} page could not be rendered"),
        ),
    }
}

/// The names of the request fields in `sent` whose flag is set.
fn sent_fields(sent: &[(bool, &str)]) -> Vec<String> {
    sent.iter()
        .filter(|(sent, _)| *sent)
        .map(|(_, name)| (*name).to_string())
        .collect()
}

/// A `request_notice` for a paging option that the request sent and the server read another way
/// (2026-12-14, v7 runs: agents sent `list` with `callsite_limit` or `include_call_trees`, and
/// `limit` without `list`, and got refusals six times in a row).
fn paging_notice(notice: &str, field: &str, message: String) -> serde_json::Value {
    serde_json::json!({
        "kind": "request_notice",
        "notice": notice,
        "field": format!("request.params.{field}"),
        "message": message,
    })
}

/// The page size of an initial list page when the request sent the unpaged view's row cap
/// (`callsite_limit`, `trail_limit`) for it: with no `limit` the cap is the page size (clamped to
/// the page maximum); next to a `limit` the cap is not applied. Either way the request says so.
fn page_limit_from_cap(
    lens: &str,
    cap_field: &str,
    limit: Option<u32>,
    cap: Option<usize>,
    notices: &mut Vec<serde_json::Value>,
) -> Option<u32> {
    match (limit, cap) {
        (limit, None) => limit,
        (Some(limit), Some(_)) => {
            notices.push(paging_notice(
                "not_applied",
                cap_field,
                format!(
                    "{lens}: {cap_field} caps the unpaged view; this request pages the list, so limit {limit} sets the page size and {cap_field} is not applied"
                ),
            ));
            Some(limit)
        }
        (None, Some(cap)) => {
            let applied = u32::try_from(cap)
                .unwrap_or(u32::MAX)
                .min(MAX_LIST_PAGE_ITEMS);
            notices.push(paging_notice(
                "default_applied",
                "limit",
                format!(
                    "{lens}: this request pages the list, which a page limit sizes; {cap_field} {cap} was taken as the page limit{}",
                    if u64::try_from(cap).unwrap_or(u64::MAX) > u64::from(applied) {
                        format!(" and clamped to the page maximum {applied}")
                    } else {
                        String::new()
                    }
                ),
            ));
            Some(applied)
        }
    }
}

pub(super) fn parse_call_page_request(
    workspace: &str,
    params: &mut ShowCallersParams,
) -> Result<CallPageRequest, McpError> {
    parse_call_page_request_with_notices(workspace, params, &mut Vec::new())
}

/// [`parse_call_page_request`] that also returns the notices of the paging options it read
/// another way (a defaulted `list`, `callsite_limit` taken as the page limit, a `list` next to
/// call trees).
pub(super) fn parse_call_page_request_with_notices(
    workspace: &str,
    params: &mut ShowCallersParams,
    notices: &mut Vec<serde_json::Value>,
) -> Result<CallPageRequest, McpError> {
    if let Some(cursor) = params.cursor.take() {
        let mut supplied = sent_fields(&[
            (target_supplied(&params.target), "target"),
            (params.list.is_some(), "list"),
            (params.depth.is_some(), "depth"),
            (params.offset.is_some(), "offset"),
            (params.limit.is_some(), "limit"),
            (
                params.view_options.callsite_limit.is_some(),
                "callsite_limit",
            ),
            (
                params.view_options.include_call_trees.is_some(),
                "include_call_trees",
            ),
        ]);
        supplied.extend(field_names(&CallListKeep::from_params(params)));
        if !supplied.is_empty() {
            let kept = ["target", "list", "depth", "limit"]
                .into_iter()
                .map(str::to_string)
                .chain(field_names(&CallListKeep::every_field()))
                .collect::<Vec<_>>();
            return Err(cursor_conflict(
                "show_callers",
                &supplied,
                &kept,
                &["offset", "callsite_limit", "include_call_trees"],
            ));
        }
        reject_old_cursor(&cursor, "show_callers", workspace)?;
        let payload: CallCursorPayload =
            decode_cursor(CALL_CURSOR_PREFIX, &cursor, "show_callers")?;
        if payload.version != CURSOR_VERSION
            || payload.limit == 0
            || payload.limit > MAX_LIST_PAGE_ITEMS
        {
            return Err(body_cursor_error(
                "cursor_invalid",
                "request.params.cursor",
                "unsupported show_callers cursor payload",
            ));
        }
        return Ok(CallPageRequest::Continue(payload));
    }
    if params.list.is_none() && params.offset.is_none() && params.limit.is_none() {
        return Ok(CallPageRequest::Legacy);
    }
    // Call trees are drawn whole and are never paged.
    if params.view_options.include_call_trees == Some(true) {
        if params.offset.is_none() && params.limit.is_none() {
            // Only `list` asked for a page: answer the trees unpaged, and say that `list` is not
            // applied (p6b-v7-07-T #129/#130 asked for the callees tree this way).
            if let Some(list) = params.list.take() {
                let name = match list {
                    CallListParam::Callers => "callers",
                    CallListParam::Callees => "callees",
                };
                notices.push(paging_notice(
                    "not_applied",
                    "list",
                    format!(
                        "show_callers: list {name} pages a flat list, and include_call_trees: true draws the call trees, which are never paged; the trees are answered and list is not applied (drop include_call_trees to page the flat {name} list)"
                    ),
                ));
            }
            return Ok(CallPageRequest::Legacy);
        }
        return Err(body_cursor_error(
            "pagination_controls_conflict",
            "request.params.include_call_trees",
            "show_callers call trees are never paged: send include_call_trees: true without offset and limit for the trees, or drop include_call_trees to page the flat list with list, offset and limit",
        ));
    }
    // `include_call_trees: false` is the paged view anyway.
    params.view_options.include_call_trees = None;
    if !target_supplied(&params.target) {
        return Err(body_cursor_error(
            "pagination_target_missing",
            "request.params.qualified_name",
            "an initial paged show_callers request requires a navigation target",
        ));
    }
    let list = match params.list {
        Some(list) => list,
        None => {
            // p7-v7-01-T #86 sent `limit` alone to cap the callers.
            notices.push(paging_notice(
                "default_applied",
                "list",
                "show_callers: offset or limit pages one list; list was not sent, so the callers list is paged (send list: callees for the callees)".to_owned(),
            ));
            CallListParam::Callers
        }
    };
    // p7-v7-04-T #78–#83 sent `callsite_limit` with `list` to cap the page.
    let limit = page_limit_from_cap(
        "show_callers",
        "callsite_limit",
        params.limit,
        params.view_options.callsite_limit.take(),
        notices,
    );
    Ok(CallPageRequest::Initial {
        target: params.target.clone(),
        list,
        depth: params.depth.unwrap_or(1),
        offset: params.offset.unwrap_or(0),
        limit: checked_list_limit(limit)?,
    })
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct TrailCursorPayload {
    version: u8,
    target: NavigationTargetParams,
    steps: Vec<TrailStepParam>,
    pub(super) graph_binding: String,
    #[serde(default)]
    pub(super) graph_parts: GraphParts,
    next_offset: u32,
    limit: u32,
    /// The role flags and view options of the first page (on-point slice 1, defect `0a 13-1`:
    /// page 2 of a `detail: inspect` trail lost its map pane).
    #[serde(flatten)]
    keep: PageViewKeep,
}

pub(super) enum TrailPageRequest {
    Legacy,
    Initial {
        target: NavigationTargetParams,
        steps: Vec<TrailStepParam>,
        offset: u32,
        limit: u32,
    },
    Continue(TrailCursorPayload),
}

pub(super) fn parse_trail_page_request(
    workspace: &str,
    params: &mut FollowTrailParams,
) -> Result<TrailPageRequest, McpError> {
    parse_trail_page_request_with_notices(workspace, params, &mut Vec::new())
}

/// [`parse_trail_page_request`] that also returns the notices of the paging options it read
/// another way (`trail_limit` taken as the page limit, or not applied next to `limit`).
pub(super) fn parse_trail_page_request_with_notices(
    workspace: &str,
    params: &mut FollowTrailParams,
    notices: &mut Vec<serde_json::Value>,
) -> Result<TrailPageRequest, McpError> {
    if let Some(cursor) = params.cursor.take() {
        let mut supplied = sent_fields(&[
            (target_supplied(&params.target), "target"),
            (!params.steps.is_empty(), "steps"),
            (params.offset.is_some(), "offset"),
            (params.limit.is_some(), "limit"),
            (params.view_options.trail_limit.is_some(), "trail_limit"),
        ]);
        supplied.extend(field_names(&PageViewKeep::from_params(
            &params.view_options,
        )));
        if !supplied.is_empty() {
            let kept = ["target", "steps", "limit"]
                .into_iter()
                .map(str::to_string)
                .chain(field_names(&PageViewKeep::every_field()))
                .collect::<Vec<_>>();
            return Err(cursor_conflict(
                "follow_trail",
                &supplied,
                &kept,
                &["offset", "trail_limit"],
            ));
        }
        reject_old_cursor(&cursor, "follow_trail", workspace)?;
        let payload: TrailCursorPayload =
            decode_cursor(TRAIL_CURSOR_PREFIX, &cursor, "follow_trail")?;
        if payload.version != TRAIL_CURSOR_VERSION
            || payload.limit == 0
            || payload.limit > MAX_LIST_PAGE_ITEMS
        {
            return Err(body_cursor_error(
                "cursor_invalid",
                "request.params.cursor",
                "unsupported follow_trail cursor payload",
            ));
        }
        return Ok(TrailPageRequest::Continue(payload));
    }
    if params.offset.is_none() && params.limit.is_none() {
        return Ok(TrailPageRequest::Legacy);
    }
    if !target_supplied(&params.target) {
        return Err(body_cursor_error(
            "pagination_target_missing",
            "request.params.qualified_name",
            "an initial paged follow_trail request requires a navigation target",
        ));
    }
    if params.steps.is_empty() {
        return Err(body_cursor_error(
            "pagination_steps_missing",
            "request.params.steps",
            "an initial paged follow_trail request requires navigation steps",
        ));
    }
    // `trail_limit` caps the unpaged trail; with paging it sizes the page when `limit` is absent.
    let limit = page_limit_from_cap(
        "follow_trail",
        "trail_limit",
        params.limit,
        params.view_options.trail_limit.take(),
        notices,
    );
    Ok(TrailPageRequest::Initial {
        target: params.target.clone(),
        steps: params.steps.clone(),
        offset: params.offset.unwrap_or(0),
        limit: checked_list_limit(limit)?,
    })
}

/// The paged `show_callers` request for the rows of `list` after the first `offset` (on-point
/// slice 1, proposal 7.6.3, defect `12 I-11`): the `next_step` of a call list that the unpaged
/// cap cut. It keeps the filters and view options of the request.
fn call_list_next_step(
    workspace: &str,
    target: &NavigationTargetParams,
    list: CallListParam,
    depth: u32,
    offset: usize,
    keep: &CallListKeep,
) -> serde_json::Value {
    let mut params = target_fields(target);
    params.insert("list".into(), serde_json::json!(list));
    if depth != 1 {
        params.insert("depth".into(), serde_json::json!(depth));
    }
    params.insert("offset".into(), serde_json::json!(offset));
    params.insert("limit".into(), serde_json::json!(DEFAULT_LIST_PAGE_ITEMS));
    params.extend(field_values(keep));
    observe_request(workspace, "show_callers", params)
}

/// The paged `follow_trail` request for the trail rows after the first `offset` (on-point slice
/// 1, proposal 7.6.3, defect `13 I-4`): the `next_step` of a trail that the unpaged cap cut.
fn trail_next_step(
    workspace: &str,
    target: &NavigationTargetParams,
    steps: &[TrailStepParam],
    offset: usize,
    keep: &PageViewKeep,
) -> serde_json::Value {
    let mut params = target_fields(target);
    params.insert("steps".into(), serde_json::json!(steps));
    params.insert("offset".into(), serde_json::json!(offset));
    params.insert("limit".into(), serde_json::json!(DEFAULT_LIST_PAGE_ITEMS));
    params.extend(field_values(keep));
    observe_request(workspace, "follow_trail", params)
}

pub(super) async fn show_callers(
    workspace: String,
    mut params: ShowCallersParams,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    let mut paging_notices = Vec::new();
    let page_request =
        parse_call_page_request_with_notices(&workspace, &mut params, &mut paging_notices)?;
    if let CallPageRequest::Continue(cursor) = &page_request {
        params.target = cursor.target.clone();
        params.depth = Some(cursor.depth);
        cursor.keep.apply(&mut params);
    }
    // On-point slice 1 (proposal 7.4.2, defect `12 I-5`): `depth: 0` is refused, and a depth
    // above the tree cap is clamped with a notice (defect `12 I-6`).
    let requested_depth = params.depth.unwrap_or(1);
    if requested_depth == 0 {
        return Err(depth_zero_error("request.params.depth", "show_callers"));
    }
    let implied = implied_caller_roles(&mut params)?;
    let keep = CallListKeep::from_params(&params);
    let target_params = params.target.clone();
    let mut notices = RenderOptions::request_notices("show_callers", &params.view_options);
    notices.extend(paging_notices);
    if requested_depth > MAX_CALL_DEPTH {
        notices.push(render::clamp_notice(
            "show_callers",
            "depth",
            u64::from(requested_depth),
            u64::from(MAX_CALL_DEPTH),
        ));
    }
    let render_options = if matches!(&page_request, CallPageRequest::Legacy) {
        RenderOptions::from_params(&params.view_options)
    } else {
        RenderOptions::from_params(&params.view_options).for_call_paging()
    }
    .with_opt_in_neighbors(&params.view_options);
    // On-point slice 5b (defect `13 I-12`): a depth above 1 adds levels of the call trees only;
    // without them it changes nothing, and the response says so.
    if requested_depth > 1 && !render_options.includes_call_trees() {
        notices.push(render::depth_without_trees_notice(
            "show_callers",
            "depth",
            requested_depth,
        ));
    }
    let view_options = parse_view_options(&params.view_options)?;
    let target = navigation_target(params.target)?;
    let (allow_stale, budget, depth, caller_crate, include_references) = (
        params.allow_stale_snapshot.unwrap_or(false),
        params.budget,
        params.depth,
        params.caller_crate,
        params.include_references.unwrap_or(false),
    );
    let (caller_target_kinds, callee_target_kinds) =
        (params.caller_target_kinds, params.callee_target_kinds);
    let directory = workspace.clone();
    observe_read(runtime, workspace, allow_stale, move |read| {
        let snap = read.snap;
        if let Some(refusal) = read.readiness_refusal()? {
            return refusal.into_v2_tool_result();
        }
        let cursor_bindings =
            (!matches!(&page_request, CallPageRequest::Legacy)).then(|| read.cursor_bindings());
        if let (CallPageRequest::Continue(cursor), Some(bindings)) =
            (&page_request, cursor_bindings.as_ref())
        {
            bindings.check(
                "show_callers",
                (&cursor.graph_binding, &cursor.graph_parts),
                next_step_request(
                    "show_callers",
                    &directory,
                    &serde_json::to_value(cursor).unwrap_or_default(),
                ),
            )?;
        }
        // On-point slice 1 (proposal 7.4.6, defect `12 I-10`): an unknown caller crate is
        // refused with the names it can mean, instead of an empty list.
        if let Some(name) = caller_crate.as_deref() {
            crate::response::require_workspace_crate(snap, "request.params.caller_crate", name)?;
        }
        let nav = navigator(snap, budget, view_options.clone());
        let view = navigate!(nav.goto_target(target), snap);
        let view = navigate!(nav.show_callers_with_options(
            &view,
            depth.unwrap_or(1),
            caller_crate.as_deref(),
            include_references,
        ));
        // Target-kind filters run before callsite_limit / paging so production-only
        // views stay honest about totals (RW-17).
        let caller_kinds =
            rmc_tools_common::audit_filters::normalize_target_kinds(&caller_target_kinds);
        let callee_kinds =
            rmc_tools_common::audit_filters::normalize_target_kinds(&callee_target_kinds);
        let view = view.filter_callgraph_target_kinds(caller_kinds.as_ref(), callee_kinds.as_ref());
        let render_options = render_options
            .with_call_filters(caller_kinds, callee_kinds)
            .with_caller_crate(caller_crate.clone());
        let mut rendered =
            RenderedContextView::from_snapshot(&view, &view_options, &render_options, snap)?;
        rendered.set_lens_coverage(
            "show_callers",
            render_options.claims_of_sent_facts(render::view_coverage(snap, &view, None, None)),
        );
        if let Some(diagnostic) = implied.clone() {
            rendered.push_diagnostic(diagnostic);
        }
        notices
            .into_iter()
            .for_each(|notice| rendered.push_diagnostic(notice));
        // On-point slice 1 (proposal 7.3, defect `12 I-19`): the graph has no call index and no
        // reference index for an item outside the workspace. Say so, instead of the generic "a
        // caller or a callee can be missing".
        if matches!(view.focus(), rmc_graph_view::Location::ExternalSymbol(_)) {
            rendered.push_diagnostic(serde_json::json!({
                "kind": "external_symbol",
                "lens": "show_callers",
                "message": "show_callers: the focus is an external symbol (outside the workspace); the graph records no calls of external symbols and no references to them, so no caller, callee, or reference is listed. Search its uses with discover by_content",
            }));
        }
        if let Some(diagnostic) = role_filter_diagnostic("show_callers", &view) {
            rendered.push_diagnostic(diagnostic);
        }
        let Some(bindings) = cursor_bindings else {
            // An unpaged list that the cap cut gets the paged request for its rest.
            for (name, list) in [
                ("callers", CallListParam::Callers),
                ("callees", CallListParam::Callees),
            ] {
                if let Some(returned) = rendered.cut_list_rows(name) {
                    let step = call_list_next_step(
                        &directory,
                        &target_params,
                        list,
                        depth.unwrap_or(1),
                        returned,
                        &keep,
                    );
                    rendered.set_list_next_step(name, step);
                }
            }
            return read.json_result(rendered, budget);
        };
        let Some((target, list, depth, offset, limit)) = (match &page_request {
            CallPageRequest::Initial {
                target,
                list,
                depth,
                offset,
                limit,
            } => Some((target.clone(), *list, *depth, *offset, *limit)),
            CallPageRequest::Continue(cursor) => Some((
                cursor.target.clone(),
                cursor.list,
                cursor.depth,
                cursor.next_offset,
                cursor.limit,
            )),
            CallPageRequest::Legacy => None,
        }) else {
            return read.json_result(rendered, budget);
        };
        let rows = rendered.list_len(match list {
            CallListParam::Callers => "callers",
            CallListParam::Callees => "callees",
        });
        rendered
            .apply_call_page(
                list,
                offset as usize,
                limit as usize,
                MAX_LIST_PAGE_BYTES,
                |next| {
                    encode_cursor(
                        CALL_CURSOR_PREFIX,
                        &CallCursorPayload {
                            version: CURSOR_VERSION,
                            target,
                            list,
                            depth,
                            graph_binding: bindings.graph,
                            graph_parts: bindings.graph_parts,
                            next_offset: next as u32,
                            limit,
                            keep,
                        },
                        "show_callers",
                    )
                    .ok()
                },
            )
            .map_err(|kind| list_page_error("show_callers", kind, offset, rows))?;
        read.json_result(rendered, budget)
    })
    .await
}

pub(super) async fn follow_trail(
    workspace: String,
    mut params: FollowTrailParams,
    runtime: &RuntimeState,
) -> Result<CallToolResult, McpError> {
    let mut paging_notices = Vec::new();
    let page_request =
        parse_trail_page_request_with_notices(&workspace, &mut params, &mut paging_notices)?;
    if let TrailPageRequest::Continue(cursor) = &page_request {
        params.target = cursor.target.clone();
        params.steps = cursor.steps.clone();
        cursor.keep.apply(&mut params.view_options);
    }
    let keep = PageViewKeep::from_params(&params.view_options);
    let (target_params, step_params) = (params.target.clone(), params.steps.clone());
    let mut notices = RenderOptions::request_notices("follow_trail", &params.view_options);
    notices.extend(paging_notices);
    // On-point slice 5b: the caps of the results that earlier steps keep in their records, as
    // the request set them (a page lifts only the cap of the paged trail).
    let step_render_options = RenderOptions::from_params(&params.view_options);
    // On-point slice 5b (defect `13 I-12`): a `show_callers` step renders its call trees with its
    // own `include_call_trees`, else the request's; a depth above 1 without trees, and a depth
    // above 8, get a notice, as in the `show_callers` lens.
    let call_trees: Vec<Option<bool>> = params
        .steps
        .iter()
        .map(|step| match step {
            TrailStepParam::ShowCallers {
                include_call_trees, ..
            } => *include_call_trees,
            _ => None,
        })
        .collect();
    for (index, step) in params.steps.iter().enumerate() {
        let TrailStepParam::ShowCallers {
            depth,
            include_call_trees,
        } = step
        else {
            continue;
        };
        let field = format!("steps[{index}].depth");
        if *depth > MAX_CALL_DEPTH {
            notices.push(render::clamp_notice(
                "follow_trail",
                &field,
                u64::from(*depth),
                u64::from(MAX_CALL_DEPTH),
            ));
        }
        let trees = include_call_trees.unwrap_or(step_render_options.includes_call_trees());
        if *depth > 1 && !trees {
            notices.push(render::depth_without_trees_notice(
                "follow_trail",
                &field,
                *depth,
            ));
        }
    }
    // The top-level call lists come from the last `show_callers` step: its own flag decides.
    let last_call_trees = params
        .steps
        .iter()
        .rposition(|step| matches!(step, TrailStepParam::ShowCallers { .. }))
        .and_then(|index| call_trees[index]);
    let render_options = if matches!(&page_request, TrailPageRequest::Legacy) {
        RenderOptions::from_params(&params.view_options)
    } else {
        RenderOptions::from_params(&params.view_options).for_trail_paging()
    }
    .with_opt_in_neighbors(&params.view_options)
    .with_opt_in_exports(&params.view_options);
    let render_options = match last_call_trees {
        Some(trees) => render_options.with_call_trees(trees),
        None => render_options,
    };
    // The role flags of the request: the role filter of the trails (`ViewOptions::with_roles`).
    let role_filter = (
        params.view_options.include_tests.unwrap_or(false),
        params.view_options.include_examples.unwrap_or(false),
    );
    let view_options = parse_view_options(&params.view_options)?;
    let target = navigation_target(params.target)?;
    let steps = params
        .steps
        .into_iter()
        .enumerate()
        .map(|(index, step)| navigation_step(index, step))
        .collect::<Result<Vec<_>, _>>()?;
    let (allow_stale, budget) = (params.allow_stale_snapshot.unwrap_or(false), params.budget);
    let directory = workspace.clone();
    observe_read(runtime, workspace, allow_stale, move |read| {
        let snap = read.snap;
        if let Some(refusal) = read.readiness_refusal()? {
            return refusal.into_v2_tool_result();
        }
        let cursor_bindings =
            (!matches!(&page_request, TrailPageRequest::Legacy)).then(|| read.cursor_bindings());
        if let (TrailPageRequest::Continue(cursor), Some(bindings)) =
            (&page_request, cursor_bindings.as_ref())
        {
            bindings.check(
                "follow_trail",
                (&cursor.graph_binding, &cursor.graph_parts),
                next_step_request(
                    "follow_trail",
                    &directory,
                    &serde_json::to_value(cursor).unwrap_or_default(),
                ),
            )?;
        }
        let views = match navigator(snap, budget, view_options.clone())
            .follow_trail_views_indexed(target, &steps)
        {
            Ok(views) => views,
            Err((step_idx, error)) => {
                return match stale_navigation_refusal(&error) {
                    Some(refusal) => refusal.into_v2_tool_result(),
                    None => {
                        let field = step_idx.and_then(|idx| match &error {
                            rmc_graph_view::ViewError::NoZoomIn(_)
                            | rmc_graph_view::ViewError::NoZoomOut(_)
                            | rmc_graph_view::ViewError::BodyAtWrongScale(_) => {
                                Some(format!("request.params.steps[{idx}].step"))
                            }
                            rmc_graph_view::ViewError::Unresolved(_)
                            | rmc_graph_view::ViewError::ExternalSymbol(_) => {
                                Some(format!("request.params.steps[{idx}].qualified_name"))
                            }
                            rmc_graph_view::ViewError::NodeIdTarget(_) => {
                                Some(format!("request.params.steps[{idx}].node_id"))
                            }
                            rmc_graph_view::ViewError::InvalidSpan(_) => {
                                Some(format!("request.params.steps[{idx}].byte_start"))
                            }
                            rmc_graph_view::ViewError::InvalidLines(_) => {
                                Some(format!("request.params.steps[{idx}].line_start"))
                            }
                            _ => None,
                        });
                        Err(navigation_error_in_field(snap, error, field.as_deref()))
                    }
                };
            }
        };
        let Some(view) = views.last() else {
            return Err(McpError::internal_error(
                "follow_trail returned no start view",
                Some(serde_json::json!({"kind": "internal_error", "field": "request"})),
            ));
        };
        let mut rendered =
            RenderedContextView::from_snapshot(view, &view_options, &render_options, snap)?;
        // The trail picks each view from the one before, so it takes the worst state of all.
        rendered.set_lens_coverage(
            "follow_trail",
            render_options.claims_of_sent_facts(render::trail_coverage(snap, &views, &steps)),
        );
        let records = render::trail_steps(snap, &views, &steps, &render_options);
        // On-point slice 5b (defect `13 I-2`): each returned trail whose rows the role filter
        // cut says so, as the call lists do.
        let trail_diagnostics = records
            .iter()
            .filter(|record| record.lens == "follow_trail" && record.result_at != "count_only")
            .filter_map(|record| {
                trail_role_filter_diagnostic(views.get(record.index)?, record.index, role_filter)
            })
            .collect::<Vec<_>>();
        // On-point slice 5b (defect `13 I-5`): a dependencies trail on an item is empty by
        // definition; it says why, instead of a coverage claim.
        for (index, step) in steps.iter().enumerate() {
            let dependencies = matches!(
                step,
                rmc_graph_view::NavStep::FollowTrail(rmc_graph_view::TrailKind::Dependencies)
            );
            let applies = views.get(index + 1).is_some_and(|view| {
                matches!(
                    view.focus(),
                    rmc_graph_view::Location::Module(_) | rmc_graph_view::Location::Crate(_)
                )
            });
            if dependencies && !applies {
                rendered.push_diagnostic(serde_json::json!({
                    "kind": "request_notice",
                    "notice": "not_applied",
                    "field": format!("request.params.steps[{index}].kind"),
                    "message": format!(
                        "follow_trail: step {} (dependencies) lists the imports of a module or a crate; its focus is neither, so the trail is empty",
                        index + 1
                    ),
                }));
            }
        }
        rendered.set_trail_steps(records);
        rendered.keep_step_results(&views, &steps, &step_render_options, &call_trees);
        // A kept trail that its cap cut gets the request that pages on: the steps up to its own.
        for (index, returned) in rendered.cut_step_trails() {
            let prefix = &step_params[..index.min(step_params.len())];
            let step = trail_next_step(&directory, &target_params, prefix, returned, &keep);
            rendered.set_step_trail_next_step(index, step);
        }
        // A kept `show_callers` step whose call list was cut by `callsite_limit` gets a working
        // paged `show_callers` request for its focus so the remaining rows are one call away.
        let call_keep = CallListKeep {
            view: keep.clone(),
            ..CallListKeep::default()
        };
        let step_call_target = |view_index: usize| -> NavigationTargetParams {
            views
                .get(view_index)
                .and_then(|step_view| step_view.focal_node())
                .map(|pin| NavigationTargetParams {
                    qualified_name: Some(pin.qualified_name().to_string()),
                    ..NavigationTargetParams::default()
                })
                .unwrap_or_else(|| target_params.clone())
        };
        let step_call_depth = |view_index: usize| -> u32 {
            view_index
                .checked_sub(1)
                .and_then(|idx| step_params.get(idx))
                .and_then(|step| match step {
                    TrailStepParam::ShowCallers { depth, .. } => Some(*depth),
                    _ => None,
                })
                .unwrap_or(1)
        };
        for (index, list_name, returned) in rendered.cut_step_callgraphs() {
            let list = match list_name {
                "callers" => CallListParam::Callers,
                "callees" => CallListParam::Callees,
                _ => continue,
            };
            let call_target = step_call_target(index);
            let depth = step_call_depth(index);
            let step = call_list_next_step(&directory, &call_target, list, depth, returned, &call_keep);
            rendered.set_step_callgraph_next_step(index, list_name, step);
        }
        // Top-level `callgraph` from a surviving `show_callers` step: attach a working paged
        // `show_callers` `next_step` for any cut list (`follow_trail` itself only pages `trail`).
        let mut top_callgraph_cut = false;
        let last_callers_view_index = step_params
            .iter()
            .rposition(|step| matches!(step, TrailStepParam::ShowCallers { .. }))
            .map(|idx| idx + 1);
        for (list_name, list) in [
            ("callers", CallListParam::Callers),
            ("callees", CallListParam::Callees),
        ] {
            if let Some(returned) = rendered.cut_list_rows(list_name) {
                top_callgraph_cut = true;
                let view_index = last_callers_view_index.unwrap_or(views.len().saturating_sub(1));
                let call_target = step_call_target(view_index);
                let depth = step_call_depth(view_index);
                let step =
                    call_list_next_step(&directory, &call_target, list, depth, returned, &call_keep);
                rendered.set_list_next_step(list_name, step);
            }
        }
        // When a non-paged step result (a `show_callers` step's call lists or an earlier kept
        // step) is truncated by a cap with no top-level pagination, mark `status.exhaustive = false`.
        if top_callgraph_cut || rendered.has_cut_step_results() {
            rendered.mark_non_exhaustive();
        }
        if let Some(diagnostic) = role_filter_diagnostic("follow_trail", view) {
            rendered.push_diagnostic(diagnostic);
        }
        trail_diagnostics
            .into_iter()
            .for_each(|diagnostic| rendered.push_diagnostic(diagnostic));
        notices
            .into_iter()
            .for_each(|notice| rendered.push_diagnostic(notice));
        let Some(bindings) = cursor_bindings else {
            // An unpaged trail that the cap cut gets the paged request for its rest.
            if let Some(returned) = rendered.cut_list_rows("trail") {
                let step =
                    trail_next_step(&directory, &target_params, &step_params, returned, &keep);
                rendered.set_list_next_step("trail", step);
            }
            return read.json_result(rendered, budget);
        };
        let surviving_trail_order = steps
            .iter()
            .rev()
            .take_while(|step| {
                !matches!(
                    step,
                    rmc_graph_view::NavStep::Goto(_)
                        | rmc_graph_view::NavStep::ZoomIn
                        | rmc_graph_view::NavStep::ZoomOut
                )
            })
            .find_map(|step| match step {
                rmc_graph_view::NavStep::FollowTrail(kind) => {
                    Some(rmc_graph_view::trail_order_by(*kind, false))
                }
                rmc_graph_view::NavStep::FollowTrailGrouped {
                    kind,
                    group_by_module,
                } => Some(rmc_graph_view::trail_order_by(*kind, *group_by_module)),
                _ => None,
            });
        let Some((target, steps, offset, limit)) = (match &page_request {
            TrailPageRequest::Initial {
                target,
                steps,
                offset,
                limit,
            } => Some((target.clone(), steps.clone(), *offset, *limit)),
            TrailPageRequest::Continue(cursor) => Some((
                cursor.target.clone(),
                cursor.steps.clone(),
                cursor.next_offset,
                cursor.limit,
            )),
            TrailPageRequest::Legacy => None,
        }) else {
            return read.json_result(rendered, budget);
        };
        let rows = rendered.list_len("trail");
        rendered
            .apply_trail_page(
                surviving_trail_order,
                offset as usize,
                limit as usize,
                MAX_LIST_PAGE_BYTES,
                |next| {
                    encode_cursor(
                        TRAIL_CURSOR_PREFIX,
                        &TrailCursorPayload {
                            version: TRAIL_CURSOR_VERSION,
                            target,
                            steps,
                            graph_binding: bindings.graph,
                            graph_parts: bindings.graph_parts,
                            next_offset: next as u32,
                            limit,
                            keep,
                        },
                        "follow_trail",
                    )
                    .ok()
                },
            )
            .map_err(|kind| list_page_error("follow_trail", kind, offset, rows))?;
        read.json_result(rendered, budget)
    })
    .await
}

/// Output-9 step 4: a test, example, or bench kind in `caller_target_kinds` names callers that the
/// default role filter removes, so it turns on that role for this request (an advisory
/// `role_filter_implied` diagnostic says so). The request flag set to `false` with such a kind is a
/// request error, because no caller can match. The same rule as the discover target kinds
/// (output-7 step 17).
fn implied_caller_roles(
    params: &mut ShowCallersParams,
) -> Result<Option<serde_json::Value>, McpError> {
    let kinds = params.caller_target_kinds.clone().unwrap_or_default();
    let mut enabled = Vec::new();
    let mut named = Vec::new();
    for (wanted, flag, param) in [
        (
            &[CrateTargetKind::Test][..],
            &mut params.view_options.include_tests,
            "include_tests",
        ),
        (
            &[CrateTargetKind::Example, CrateTargetKind::Bench][..],
            &mut params.view_options.include_examples,
            "include_examples",
        ),
    ] {
        let hit: Vec<&'static str> = kinds
            .iter()
            .filter(|kind| wanted.contains(kind))
            .map(|kind| kind.as_str())
            .collect();
        if hit.is_empty() {
            continue;
        }
        match *flag {
            Some(false) => {
                return Err(McpError::invalid_params(
                    format!(
                        "show_callers: caller_target_kinds names {}, but {param} is false, so no caller can match; set {param}: true, or remove {} from caller_target_kinds",
                        hit.join(", "),
                        hit.join(", ")
                    ),
                    Some(serde_json::json!({
                        "kind": "conflicting_fields",
                        "field": format!("request.params.{param}"),
                    })),
                ));
            }
            Some(true) => {}
            None => {
                *flag = Some(true);
                enabled.push(param);
                named.extend(hit);
            }
        }
    }
    Ok((!enabled.is_empty()).then(|| {
        serde_json::json!({
            "kind": "role_filter_implied",
            "lens": "show_callers",
            "because": "caller_target_kinds",
            "target_kinds": named,
            "enabled": enabled,
            "message": format!(
                "show_callers: caller_target_kinds names {}, which the default role filter removes, so this request turned on {}",
                named.join(", "),
                enabled.join(" and ")
            ),
        })
    }))
}

/// On-point slice 5b (defect `13 I-2`): the `role_filter` diagnostic of a trail whose rows the
/// role filter cut (callers, references, importers): how many by role, of which step, and the flag
/// that shows them. `None` when it cut none, or the trail kind has no role filter.
fn trail_role_filter_diagnostic(
    view: &rmc_graph_view::ContextView,
    step: usize,
    (include_tests, include_examples): (bool, bool),
) -> Option<serde_json::Value> {
    let (excluded, unit) = view.trail_excluded()?;
    if excluded.total() == 0 {
        return None;
    }
    let by_role = [
        ("test", excluded.test),
        ("test_support", excluded.test_support),
        ("example_bench", excluded.example_bench),
    ]
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .collect::<std::collections::BTreeMap<_, _>>();
    let breakdown = by_role
        .iter()
        .map(|(role, count)| format!("{count} {role}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut flags = Vec::new();
    if !include_tests && (excluded.test > 0 || excluded.test_support > 0) {
        flags.push("include_tests=true");
    }
    if !include_examples && excluded.example_bench > 0 {
        flags.push("include_examples=true");
    }
    let hint = if flags.is_empty() {
        String::new()
    } else {
        format!("; pass {} to see them", flags.join(" and "))
    };
    let what = unit.replace('_', " ");
    Some(serde_json::json!({
        "kind": "role_filter",
        "hidden": excluded.total(),
        "by_role": by_role,
        "unit": unit,
        "step": step,
        "message": format!(
            "follow_trail: step {step} hid {} {what} of the focus and its copies by role ({breakdown}){hint}",
            excluded.total()
        ),
    }))
}

/// The `role_filter` diagnostic of a view with a call list (output-9 step 4): the caller sites of
/// the focus and of its copies that the role filter removed, by the role of the code that holds
/// them. `None` when it removed none.
fn role_filter_diagnostic(
    lens: &'static str,
    view: &rmc_graph_view::ContextView,
) -> Option<serde_json::Value> {
    let callgraph = view.callgraph()?;
    let excluded = callgraph.excluded_callers();
    if excluded.total() == 0 {
        return None;
    }
    let filter = callgraph.role_filter();
    // On-point slice 1 (proposal 7.1.6): one line, "N caller sites hidden by role", with the
    // count of each role that has one, and the flag that shows them.
    let by_role = [
        ("test", excluded.test),
        ("test_support", excluded.test_support),
        ("example_bench", excluded.example_bench),
    ]
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .collect::<std::collections::BTreeMap<_, _>>();
    let breakdown = by_role
        .iter()
        .map(|(role, count)| format!("{count} {role}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut flags = Vec::new();
    if !filter.include_tests && (excluded.test > 0 || excluded.test_support > 0) {
        flags.push("include_tests=true");
    }
    if !filter.include_examples && excluded.example_bench > 0 {
        flags.push("include_examples=true");
    }
    let hint = if flags.is_empty() {
        String::new()
    } else {
        format!("; pass {} to see them", flags.join(" and "))
    };
    Some(serde_json::json!({
        "kind": "role_filter",
        "hidden": excluded.total(),
        "by_role": by_role,
        "unit": "caller_sites",
        "message": format!(
            "{lens}: {} caller sites of the focus and its copies hidden by role ({breakdown}){hint}",
            excluded.total()
        ),
    }))
}

#[cfg(test)]
#[path = "../tests/observe_lists_tests.rs"]
mod tests;
