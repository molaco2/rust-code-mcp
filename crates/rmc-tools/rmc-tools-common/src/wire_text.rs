//! The text of a tool result, as a client shows it (on-point output format).
//!
//! One rule for every tool of this server. The router applies it to every tool result
//! (`rmc-server`, `call_tool` and `canonical_envelope`), and `discover` and `observe` count their
//! `token_cost` with [`sent_len`], so the count is the size of what is sent.
//!
//! 1. **Indented JSON.** A JSON text block is written with two-space indentation, one member per
//!    line. An array of at most [`MAX_ITEMS`] scalars whose line fits in [`MAX_LINE`] bytes is
//!    written on the line of its key, so a kinds list `["lib", "test"]` takes one line, not four.
//! 2. **Source text is not a JSON string.** File lines go in a plain-text
//!    content block after the JSON block they belong to: one header line
//!    `// <file>:<first line>-<last line>`, then the lines as the file has
//!    them (or prefixed with `N: ` for `workspace` `read` in `lines` mode
//!    unless `line_numbers` is `false`). The JSON keeps the object with its
//!    file and lines, and names the block via `<field>_block` (its index in
//!    the result's `content` list; the JSON block of a one-block result is 0).
//!    Four kinds of object carry lifted plain-text blocks:
//!    - a `body` object with `file` and `text` (`observe` `show_body`, a trail's `show_body`
//!      step, a zoom's attached body): `text` becomes `text_block`;
//!    - an object with `path` and `content` (`workspace` `read`, each file of `workspace`
//!      `instructions`): `content` becomes `content_block`;
//!    - a Discover `data` object with `candidates` and a non-empty `outline` string (`discover`
//!      `list_contents(format="outline")`, excluding `build_codemap(format="all")` and unrelated
//!      objects): `outline` becomes `outline_block`;
//!    - a `workspace` `files` object with `start_path`, `total_exact`, `returned`, and a
//!      non-empty `paths` string (compact `view="compact"`): `paths` becomes `paths_block`.
//!
//!    An empty text stays in the JSON, as `""`.
//!
//! The rule is idempotent: a result written by it is written again unchanged, because its JSON
//! holds no source text and a source block is not JSON (it starts with its `//` header).

use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Map, Value};

/// The longest line that a joined array can make, in bytes, with its indentation.
pub const MAX_LINE: usize = 100;
/// The most items that a joined array can have.
pub const MAX_ITEMS: usize = 8;

/// The indented JSON text of `value` (rule 1).
pub fn render_json(value: &Value) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    compact_short_arrays_in_text(&pretty).unwrap_or(pretty)
}

/// Extract every lifted plain-text field of `value` into trailing blocks (rule 2), replacing each
/// `text` / `content` / `outline` / `paths` member with `text_block` / `content_block` /
/// `outline_block` / `paths_block` starting at block index `first`.
pub fn extract_source_blocks(value: &mut Value, first: usize) -> Vec<String> {
    let mut sources = Vec::new();
    take_source_texts(value, first, &mut sources);
    sources
}

/// The text blocks of `value`: its indented JSON first, then one block for each source text it
/// carries (rule 2), in document order. `base` is the index that the JSON block takes in the
/// result's `content` list; the source blocks follow it.
pub fn render_blocks(mut value: Value, base: usize) -> Vec<String> {
    let sources = extract_source_blocks(&mut value, base + 1);
    let mut blocks = Vec::with_capacity(1 + sources.len());
    blocks.push(render_json(&value));
    blocks.extend(sources);
    blocks
}

/// The bytes that `value` takes as sent: the sum of its blocks ([`render_blocks`]).
pub fn sent_len(value: &Value) -> usize {
    render_blocks(value.clone(), 0)
        .iter()
        .map(String::len)
        .sum()
}

/// `result` with every JSON text block written by the rule, its source texts in blocks of their
/// own right after it. A block that is not a JSON object or array stays as it is.
pub fn render_result(mut result: CallToolResult) -> CallToolResult {
    let mut out: Vec<ContentBlock> = Vec::with_capacity(result.content.len());
    for content in std::mem::take(&mut result.content) {
        let json = match &content {
            ContentBlock::Text(text) => parse_json_text(&text.text),
            _ => None,
        };
        match json {
            Some(value) => {
                let base = out.len();
                out.extend(
                    render_blocks(value, base)
                        .into_iter()
                        .map(ContentBlock::text),
                );
            }
            None => out.push(content),
        }
    }
    result.content = out;
    result
}

/// Finalize a non-envelope JSON tool result (e.g. `workspace`): drop null object members
/// (preserving `kept_nulls`), extract lifted plain-text blocks (`content` -> `content_block`,
/// `paths` -> `paths_block`, `outline` -> `outline_block`, `body.text` -> `text_block`), converge
/// top-level `token_cost` (`ceil(total_sent_text_bytes / 4)` over all content text blocks), and
/// render indented JSON with compact short arrays.
pub fn finalize_json_result_with_token_cost(
    mut result: CallToolResult,
    kept_nulls: &[&[&str]],
) -> CallToolResult {
    if result.is_error == Some(true) {
        return result;
    }
    let mut blocks = std::mem::take(&mut result.content).into_iter();
    let Some(first) = blocks.next() else {
        return result;
    };
    let parsed = match &first {
        ContentBlock::Text(text) => parse_json_text(&text.text).filter(Value::is_object),
        _ => None,
    };
    let Some(mut value) = parsed else {
        let mut restored = vec![first];
        restored.extend(blocks);
        result.content = restored;
        return render_result(result);
    };
    crate::wire_shape::drop_null_members_keeping(&mut value, kept_nulls);
    let sources = extract_source_blocks(&mut value, 1);
    let trailing = render_trailing_blocks(blocks, 1 + sources.len(), kept_nulls);
    let extra_len: usize = sources.iter().map(String::len).sum::<usize>()
        + trailing
            .iter()
            .filter_map(|block| block.as_text().map(|text| text.text.len()))
            .sum::<usize>();
    let json_text = converge_top_level_token_cost(&mut value, extra_len);
    let mut out = Vec::with_capacity(1 + sources.len() + trailing.len());
    out.push(ContentBlock::text(json_text));
    out.extend(sources.into_iter().map(ContentBlock::text));
    out.extend(trailing);
    result.content = out;
    if let Some(structured) = result.structured_content.as_mut() {
        crate::wire_shape::drop_null_members_keeping(structured, kept_nulls);
    }
    result
}

fn render_trailing_blocks(
    blocks: impl Iterator<Item = ContentBlock>,
    mut base: usize,
    kept_nulls: &[&[&str]],
) -> Vec<ContentBlock> {
    let mut out = Vec::new();
    for block in blocks {
        let json = match &block {
            ContentBlock::Text(text) => parse_json_text(&text.text),
            _ => None,
        };
        match json {
            Some(mut extra) => {
                crate::wire_shape::drop_null_members_keeping(&mut extra, kept_nulls);
                let rendered = render_blocks(extra, base);
                base += rendered.len();
                out.extend(rendered.into_iter().map(ContentBlock::text));
            }
            None => {
                base += 1;
                out.push(block);
            }
        }
    }
    out
}

fn converge_top_level_token_cost(value: &mut Value, extra_len: usize) -> String {
    let mut cost = 0usize;
    let mut json_text = String::new();
    for _ in 0..8 {
        if let Some(object) = value.as_object_mut() {
            object.insert("token_cost".to_owned(), Value::from(cost));
        }
        json_text = render_json(value);
        let next = (json_text.len() + extra_len).div_ceil(4);
        if next == cost {
            break;
        }
        cost = next;
    }
    json_text
}

/// The text with its short scalar arrays on one line, or `None` when the text is not indented
/// JSON or has no such array. Only the layout changes; the parsed value is the same.
pub fn compact_short_arrays_in_text(text: &str) -> Option<String> {
    let start = text.trim_start();
    if !(start.starts_with('{') || start.starts_with('[')) || !text.contains('\n') {
        return None;
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut changed = false;
    let mut index = 0;
    while index < lines.len() {
        if let Some((joined, next)) = joined_array(&lines, index) {
            out.push(joined);
            index = next;
            changed = true;
        } else {
            out.push(lines[index].to_owned());
            index += 1;
        }
    }
    changed.then(|| out.join("\n"))
}

fn parse_json_text(text: &str) -> Option<Value> {
    let start = text.trim_start();
    if !(start.starts_with('{') || start.starts_with('[')) {
        return None;
    }
    serde_json::from_str(text).ok()
}

/// Move every source text of `value` into `blocks` (rule 2). The first block taken gets the
/// index `first`, the next `first + 1`, and so on.
fn take_source_texts(value: &mut Value, first: usize, blocks: &mut Vec<String>) {
    match value {
        Value::Object(object) => {
            take_file_content(object, first, blocks);
            take_outline_block(object, first, blocks);
            take_paths_block(object, first, blocks);
            for (key, member) in object.iter_mut() {
                if key == "body"
                    && let Value::Object(body) = member
                {
                    take_body_text(body, first, blocks);
                }
                take_source_texts(member, first, blocks);
            }
        }
        Value::Array(items) => {
            for item in items {
                take_source_texts(item, first, blocks);
            }
        }
        _ => {}
    }
}

/// A `body` object's `text` (`show_body`): the header names its file and its lines.
fn take_body_text(body: &mut Map<String, Value>, first: usize, blocks: &mut Vec<String>) {
    let Some(Value::String(file)) = body.get("file") else {
        return;
    };
    if !matches!(body.get("text"), Some(Value::String(text)) if !text.is_empty()) {
        return;
    }
    let mut header = format!("// {file}");
    if let Some(start) = body.get("line_start").and_then(Value::as_u64) {
        let end = body
            .get("line_end")
            .and_then(Value::as_u64)
            .unwrap_or(start);
        header.push_str(&format!(":{start}-{end}"));
    }
    let Some(Value::String(text)) = body.remove("text") else {
        return;
    };
    body.insert("text_block".to_owned(), Value::from(first + blocks.len()));
    blocks.push(format!("{header}\n{text}"));
}

/// The `content` of an object with a `path` (`workspace` `read` and `instructions`): the header
/// names the path and, for a read, the returned lines (or bytes).
///
/// In `lines` mode, prefix each line with `N: ` starting at `returned_start`
/// unless `line_numbers` is `false`. `bytes` mode and `instructions` stay raw.
fn take_file_content(object: &mut Map<String, Value>, first: usize, blocks: &mut Vec<String>) {
    let Some(Value::String(path)) = object.get("path") else {
        return;
    };
    if !matches!(object.get("content"), Some(Value::String(content)) if !content.is_empty()) {
        return;
    }
    let coordinate_mode = object.get("coordinate_mode").and_then(Value::as_str);
    let is_bytes = coordinate_mode == Some("bytes");
    let returned_start = object.get("returned_start").and_then(Value::as_u64);
    let returned_end = object.get("returned_end").and_then(Value::as_u64);
    // Compact lines-mode reads omit `coordinate_mode` (and omit `total_lines` when stopping before
    // EOF), whereas bytes mode always sets `coordinate_mode: "bytes"` and `instructions` omits
    // both `total_lines` and `returned_start`/`returned_end`.
    let is_lines = coordinate_mode == Some("lines")
        || (coordinate_mode.is_none()
            && (object.contains_key("total_lines")
                || (returned_start.is_some() && returned_end.is_some())));
    let line_numbers = object
        .get("line_numbers")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut header = format!("// {path}");
    if let (Some(start), Some(end)) = (returned_start, returned_end) {
        if is_bytes {
            header.push_str(&format!(", bytes {start}-{end}"));
        } else {
            header.push_str(&format!(":{start}-{end}"));
        }
    }
    let Some(Value::String(content)) = object.remove("content") else {
        return;
    };
    let rendered = match (is_lines, returned_start, line_numbers) {
        (true, Some(start), true) => prefix_line_numbers(&content, start),
        _ => content,
    };
    object.insert(
        "content_block".to_owned(),
        Value::from(first + blocks.len()),
    );
    blocks.push(format!("{header}\n{rendered}"));
}

/// A Discover `data` object's non-empty `outline` string (`list_contents(format="outline")`):
/// moved verbatim into a trailing plain-text block referenced by `outline_block`.
fn take_outline_block(object: &mut Map<String, Value>, first: usize, blocks: &mut Vec<String>) {
    // Scope strictly to Discover envelope `data` objects (which carry `candidates`), leaving
    // `build_codemap(format="all")` `{json, mermaid, outline}` and unrelated objects intact.
    if !object.get("candidates").is_some_and(Value::is_array) {
        return;
    }
    if !matches!(object.get("outline"), Some(Value::String(outline)) if !outline.is_empty()) {
        return;
    }
    let Some(Value::String(outline)) = object.remove("outline") else {
        return;
    };
    object.insert(
        "outline_block".to_owned(),
        Value::from(first + blocks.len()),
    );
    blocks.push(outline);
}

/// A compact `workspace(action="files")` object's non-empty `paths` string: moved verbatim into a
/// trailing plain-text block referenced by `paths_block`.
fn take_paths_block(object: &mut Map<String, Value>, first: usize, blocks: &mut Vec<String>) {
    // Scope strictly to compact `workspace(action="files")` responses (`start_path`,
    // `total_exact`, `returned`, no `entries`/`matches`), leaving unrelated objects intact.
    if !object.get("start_path").is_some_and(Value::is_string)
        || !object.get("total_exact").is_some_and(Value::is_boolean)
        || !object.get("returned").is_some_and(Value::is_u64)
        || object.contains_key("entries")
        || object.contains_key("matches")
    {
        return;
    }
    if !matches!(object.get("paths"), Some(Value::String(paths)) if !paths.is_empty()) {
        return;
    }
    let Some(Value::String(paths)) = object.remove("paths") else {
        return;
    };
    object.insert("paths_block".to_owned(), Value::from(first + blocks.len()));
    blocks.push(paths);
}

/// Prefix each line in `content` with `N: ` starting at `start`, preserving
/// exact trailing newlines and emitting nothing for empty input.
fn prefix_line_numbers(content: &str, start: u64) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(content.len());
    for (index, line) in content.split_inclusive('\n').enumerate() {
        let line_no = u64::try_from(index)
            .ok()
            .and_then(|offset| start.checked_add(offset))
            .unwrap_or(u64::MAX);
        let _ = write!(out, "{line_no}: {line}");
    }
    out
}

/// The array that opens on line `open`, on one line, and the index of the line after it. `None`
/// when the line does not open an array, or the array has a non-scalar item, is empty, or is too
/// long.
fn joined_array(lines: &[&str], open: usize) -> Option<(String, usize)> {
    let head = lines[open];
    if !head.ends_with('[') {
        return None;
    }
    let indent = indentation(head);
    let mut items = Vec::new();
    let mut index = open + 1;
    while let Some(line) = lines.get(index) {
        let trimmed = line.trim_start();
        let depth = indentation(line);
        if depth == indent && (trimmed == "]" || trimmed == "],") {
            if items.is_empty() {
                return None;
            }
            let joined = format!("{head}{}{trimmed}", items.join(", "));
            return (joined.len() <= MAX_LINE).then_some((joined, index + 1));
        }
        if depth != indent + 2 || items.len() == MAX_ITEMS {
            return None;
        }
        let item = trimmed.strip_suffix(',').unwrap_or(trimmed);
        if !is_scalar(item) {
            return None;
        }
        items.push(item);
        index += 1;
    }
    None
}

fn indentation(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// One JSON scalar on its own line: a string, a number, `true`, `false`, or `null`. An indented
/// JSON text writes each array item on its own line, so a string item is complete on its line.
fn is_scalar(item: &str) -> bool {
    match item.as_bytes().first() {
        Some(b'"') => item.len() >= 2 && item.ends_with('"'),
        Some(b'-' | b'0'..=b'9') => item.parse::<f64>().is_ok(),
        _ => matches!(item, "true" | "false" | "null"),
    }
}

#[cfg(test)]
#[path = "../tests/wire_text_tests.rs"]
mod tests;
