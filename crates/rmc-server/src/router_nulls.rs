//! Null members are not sent.
//!
//! Every tool result goes through [`drop_null_members`] when the router returns it: an object
//! member whose value is `null` is removed at every level of a JSON text content block, so a
//! client never reads a field that only says "no value". Array elements keep their place (a `null`
//! element is data), and empty arrays and objects stay. A member whose `null` the tool description
//! gives a meaning is kept ([`MEANINGFUL_NULLS`]).
//!
//! The rewrite keeps the member order of the text: the granular tools serialize their structs in
//! field order, and a `serde_json::Value` round trip would sort the keys. A text that has no null
//! member, or that is not a JSON object or array, is not rewritten.

use rmcp::model::{CallToolResult, ContentBlock};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};

/// The object members whose `null` a tool description names, as a tool name and the path of object
/// keys from the top of the response (array elements add nothing to the path).
const MEANINGFUL_NULLS: &[(&str, &[&str])] = &[
    // workspace(action="prepare"): "cost stays null unless the provider reported one".
    ("workspace", &["provider_usage", "cost"]),
];

/// The tools whose result is data that must stay as the tool wrote it. `tool_schema` returns the
/// tool's JSON Schema, whose `"default": null` members are part of the schema: the result must
/// be equal to the schema that `tools/list` gives.
const VERBATIM_TOOLS: &[&str] = &["tool_schema"];

/// Whether `tool` must pass through the router verbatim (neither null-dropped nor compacted).
pub(crate) fn is_verbatim_tool(tool: &str) -> bool {
    VERBATIM_TOOLS.contains(&tool)
}

fn meaningful_nulls(tool: &str) -> Vec<&'static [&'static str]> {
    MEANINGFUL_NULLS
        .iter()
        .filter(|(name, _)| *name == tool)
        .map(|(_, path)| *path)
        .collect()
}

/// Remove null object members in place from a parsed [`serde_json::Value`] for `tool`, keeping
/// array-element `null`s, empty containers, and [`MEANINGFUL_NULLS`]. Used by
/// [`super::canonical_envelope`] so canonical verbs perform null removal in the same single
/// `serde_json::Value` pass as envelope hoisting.
pub(crate) fn drop_null_members_in_value_for_tool(
    tool: &str,
    value: &mut serde_json::Value,
) -> usize {
    if is_verbatim_tool(tool) {
        return 0;
    }
    let kept = meaningful_nulls(tool);
    drop_null_members_in_value(value, &kept)
}

/// Remove the null object members from every JSON text block and the structured content of a
/// tool result, except the [`MEANINGFUL_NULLS`] of `tool`. The result of a [`VERBATIM_TOOLS`]
/// tool does not change.
pub(crate) fn drop_null_members(tool: &str, mut result: CallToolResult) -> CallToolResult {
    if is_verbatim_tool(tool) {
        return result;
    }
    let kept = meaningful_nulls(tool);
    for content in &mut result.content {
        if let ContentBlock::Text(text) = content
            && let Some(rewritten) = drop_null_members_in_text(&text.text, &kept)
        {
            text.text = rewritten;
        }
    }
    if let Some(structured) = result.structured_content.as_mut() {
        drop_null_members_in_value(structured, &kept);
    }
    result
}

/// The text without its null object members, or `None` when the text has none or is not a JSON
/// object or array.
pub(crate) fn drop_null_members_in_text(text: &str, kept: &[&[&str]]) -> Option<String> {
    let start = text.trim_start();
    if !(start.starts_with('{') || start.starts_with('[')) {
        return None;
    }
    let mut node: Node = serde_json::from_str(text).ok()?;
    if node.drop_nulls(kept) == 0 {
        return None;
    }
    // Keep the layout of the text: a compact text stays compact, an indented one stays indented.
    if text.contains('\n') {
        serde_json::to_string_pretty(&node).ok()
    } else {
        serde_json::to_string(&node).ok()
    }
}

fn is_kept(kept: &[&[&str]], path: &[String], key: &str) -> bool {
    kept.iter().any(|kept_path| {
        kept_path.len() == path.len() + 1
            && kept_path[..path.len()]
                .iter()
                .zip(path)
                .all(|(kept_key, key)| kept_key == key)
            && kept_path[path.len()] == key
    })
}

fn drop_null_members_in_value(value: &mut serde_json::Value, kept: &[&[&str]]) -> usize {
    enum Work<'a> {
        Visit(&'a mut serde_json::Value),
        EnterKey(String, &'a mut serde_json::Value),
        PopPath,
    }
    let mut path = Vec::new();
    let mut stack = vec![Work::Visit(value)];
    let mut dropped = 0;
    while let Some(step) = stack.pop() {
        match step {
            Work::PopPath => {
                path.pop();
            }
            Work::EnterKey(key, member) => {
                path.push(key);
                stack.push(Work::PopPath);
                stack.push(Work::Visit(member));
            }
            Work::Visit(serde_json::Value::Object(members)) => {
                let before = members.len();
                members.retain(|key, member| !member.is_null() || is_kept(kept, &path, key));
                dropped += before - members.len();
                for (key, member) in members.iter_mut() {
                    stack.push(Work::EnterKey(key.clone(), member));
                }
            }
            Work::Visit(serde_json::Value::Array(items)) => {
                stack.extend(items.iter_mut().map(Work::Visit));
            }
            Work::Visit(_) => {}
        }
    }
    dropped
}

/// A JSON value that keeps the member order of its text.
enum Node {
    Scalar(serde_json::Value),
    Array(Vec<Node>),
    Object(Vec<(String, Node)>),
}

impl Node {
    fn drop_nulls(&mut self, kept: &[&[&str]]) -> usize {
        enum Work<'a> {
            Visit(&'a mut Node),
            EnterKey(String, &'a mut Node),
            PopPath,
        }
        let mut path = Vec::new();
        let mut stack = vec![Work::Visit(self)];
        let mut dropped = 0;
        while let Some(step) = stack.pop() {
            match step {
                Work::PopPath => {
                    path.pop();
                }
                Work::EnterKey(key, member) => {
                    path.push(key);
                    stack.push(Work::PopPath);
                    stack.push(Work::Visit(member));
                }
                Work::Visit(Node::Scalar(_)) => {}
                Work::Visit(Node::Array(items)) => {
                    stack.extend(items.iter_mut().map(Work::Visit));
                }
                Work::Visit(Node::Object(members)) => {
                    let before = members.len();
                    members.retain(|(key, member)| {
                        !matches!(member, Node::Scalar(serde_json::Value::Null))
                            || is_kept(kept, &path, key)
                    });
                    dropped += before - members.len();
                    for (key, member) in members.iter_mut() {
                        stack.push(Work::EnterKey(key.clone(), member));
                    }
                }
            }
        }
        dropped
    }
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Node::Scalar(value) => value.serialize(serializer),
            Node::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
            Node::Object(members) => {
                let mut map = serializer.serialize_map(Some(members.len()))?;
                for (key, member) in members {
                    map.serialize_entry(key, member)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(NodeVisitor)
    }
}

struct NodeVisitor;

impl<'de> Visitor<'de> for NodeVisitor {
    type Value = Node;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Node, E> {
        Ok(Node::Scalar(value.into()))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Node, E> {
        Ok(Node::Scalar(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Node, E> {
        Ok(Node::Scalar(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Node, E> {
        Ok(Node::Scalar(
            serde_json::Number::from_f64(value)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
        ))
    }

    fn visit_str<E>(self, value: &str) -> Result<Node, E> {
        Ok(Node::Scalar(value.into()))
    }

    fn visit_string<E>(self, value: String) -> Result<Node, E> {
        Ok(Node::Scalar(value.into()))
    }

    fn visit_unit<E>(self) -> Result<Node, E> {
        Ok(Node::Scalar(serde_json::Value::Null))
    }

    fn visit_none<E>(self) -> Result<Node, E> {
        Ok(Node::Scalar(serde_json::Value::Null))
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Node, D::Error> {
        Node::deserialize(deserializer)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Node, A::Error> {
        let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Node::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Node, A::Error> {
        let mut members = Vec::with_capacity(map.size_hint().unwrap_or(0));
        while let Some((key, member)) = map.next_entry::<String, Node>()? {
            members.push((key, member));
        }
        Ok(Node::Object(members))
    }
}

#[cfg(test)]
#[path = "../tests/router_nulls_tests.rs"]
mod tests;
