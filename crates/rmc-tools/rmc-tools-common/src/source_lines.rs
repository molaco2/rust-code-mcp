//! 1-based line positions for the byte spans of a graph-read response.
//!
//! The graph gives positions as byte spans. A reader goes to the source by line, so every JSON
//! object of a discover or observe response that has a `file` and a byte span gets `line_start`
//! and `line_end` ([`LineLocator::annotate`]). The byte span stays: it is the exact position of a
//! `file` + `byte_start`/`byte_end` observe target.
//!
//! The lines come from the snapshot's checked line table (`OpenedSnapshot::line_to_byte`): it reads
//! the file and compares its hash and length with the source fact that the snapshot sealed. When
//! the file no longer matches the snapshot, or the snapshot has no source fact for it (a generated
//! `__rmc_expansion` file), the object gets no line: a line from other text would be a guess.
//! Each file is read one time for each response.
//!
//! An object whose `file` is a stored macro expansion (`__rmc_expansion/<id>.rs`, for example a
//! method that a `#[derive]` adds) is moved first to the workspace call site of that macro
//! ([`ExpansionSites::relocate`], on-point slice 4b): its `file` and byte span become the call's,
//! it gets `generated: true`, and then its lines. No reader can open an expansion file.

use std::collections::HashMap;
use std::sync::Arc;

use rmc_graph_model::SourceFileId;
use rmc_graph_store::OpenedSnapshot;
use serde_json::{Map, Value};

/// The path prefix of a stored macro expansion (`SourceFileFact::virtual_path`).
const EXPANSION_PREFIX: &str = "__rmc_expansion/";

/// Whether `file` names a stored macro expansion (`__rmc_expansion/<id>.rs`), a file that exists
/// only in the snapshot.
pub fn is_expansion_path(file: &str) -> bool {
    file.starts_with(EXPANSION_PREFIX)
}

/// The workspace call site of a stored expansion: `(file, start, end)` of the macro call whose
/// output it is.
pub type CallSite = (String, u32, u32);

/// The workspace call sites of the expansion files of one response, each looked up once.
pub struct ExpansionSites<'a> {
    source: Box<dyn FnMut(&str) -> Option<CallSite> + 'a>,
    sites: HashMap<String, Option<CallSite>>,
}

impl<'a> ExpansionSites<'a> {
    /// The call sites that `snap`'s expansion origins give.
    pub fn new(snap: &'a OpenedSnapshot) -> Self {
        Self::with_source(move |file| root_call_site(snap, file))
    }

    /// Call sites from `source`, which gives `None` for a file with no known call site.
    pub fn with_source(source: impl FnMut(&str) -> Option<CallSite> + 'a) -> Self {
        Self {
            source: Box::new(source),
            sites: HashMap::new(),
        }
    }

    /// The workspace call site of the expansion file `file`; `None` for a workspace file, and for
    /// an expansion that the snapshot has no origin for.
    pub fn call_site(&mut self, file: &str) -> Option<CallSite> {
        if !is_expansion_path(file) {
            return None;
        }
        let Self { source, sites } = self;
        sites
            .entry(file.to_owned())
            .or_insert_with(|| source(file))
            .clone()
    }

    /// Move every object of `value` whose `file` is an expansion file to its call site: the call's
    /// `file`, its byte span in each span member the object has (`span`, `snapshot_span`, or
    /// `start` and `end`), and `generated: true`. Returns the number of objects moved.
    pub fn relocate(&mut self, value: &mut Value) -> usize {
        match value {
            Value::Array(items) => items.iter_mut().map(|item| self.relocate(item)).sum(),
            Value::Object(object) => {
                let nested: usize = object
                    .values_mut()
                    .map(|member| self.relocate(member))
                    .sum();
                nested + usize::from(self.relocate_object(object))
            }
            _ => 0,
        }
    }

    fn relocate_object(&mut self, object: &mut Map<String, Value>) -> bool {
        let Some(file) = object.get("file").and_then(Value::as_str) else {
            return false;
        };
        let Some((path, start, end)) = self.call_site(file) else {
            return false;
        };
        object.insert("file".to_owned(), Value::from(path));
        if object.contains_key("byte_start") && object.contains_key("byte_end") {
            object.insert("byte_start".to_owned(), Value::from(start));
            object.insert("byte_end".to_owned(), Value::from(end));
        }
        object.insert("generated".to_owned(), Value::Bool(true));
        true
    }
}

/// The workspace call site of the expansion file `file`: its origin's call site, or, for an
/// expansion inside another expansion, the call site of the outer one, up to the first workspace
/// file (as the audits' `root_call_site`). `None` when an origin is missing or the chain is longer
/// than the bound.
fn root_call_site(snap: &OpenedSnapshot, file: &str) -> Option<CallSite> {
    let txn = snap.read_txn().ok()?;
    let workspace_hash = &snap.manifest().workspace_hash;
    let mut current = SourceFileId::from_components(&[workspace_hash, "source-file", file]);
    for _ in 0..64 {
        let origin = txn
            .expansion_origins_for_output(current)
            .ok()?
            .filter_map(Result::ok)
            .find(|origin| origin.virtual_file == current)?;
        let caller = txn.source_file(origin.call_site.file).ok()??;
        if !caller.is_virtual() {
            return Some((caller.path, origin.call_site.start, origin.call_site.end));
        }
        current = origin.call_site.file;
    }
    None
}

/// The 1-based first and last line of the byte span `start..end`, from the byte offsets at which
/// the lines of the file start (`line_starts[0]` is 0). An empty span is on the line of `start`.
/// `None` for a reversed span or an empty table.
pub fn line_range(line_starts: &[u32], start: u32, end: u32) -> Option<(u32, u32)> {
    if start > end || line_starts.is_empty() {
        return None;
    }
    let line_of = |byte: u32| line_starts.partition_point(|&offset| offset <= byte) as u32;
    // `end` is exclusive: the last byte of the span is `end - 1`.
    let last = if end > start { end - 1 } else { start };
    Some((line_of(start), line_of(last)))
}

/// The line tables of one response, read once for each file.
pub struct LineLocator<'a> {
    source: Box<dyn FnMut(&str) -> Option<Arc<Vec<u32>>> + 'a>,
    tables: HashMap<String, Option<Arc<Vec<u32>>>>,
}

impl<'a> LineLocator<'a> {
    /// The checked line tables of `snap`.
    pub fn new(snap: &'a OpenedSnapshot) -> Self {
        Self::with_source(move |file| snap.line_to_byte(file).ok())
    }

    /// Line tables from `source`, which gives `None` for a file that has no checked table.
    pub fn with_source(source: impl FnMut(&str) -> Option<Arc<Vec<u32>>> + 'a) -> Self {
        Self {
            source: Box::new(source),
            tables: HashMap::new(),
        }
    }

    /// The 1-based lines of `start..end` in `file`, or `None` when the file has no checked table.
    pub fn lines(&mut self, file: &str, start: u32, end: u32) -> Option<(u32, u32)> {
        let Self { source, tables } = self;
        let table = tables
            .entry(file.to_owned())
            .or_insert_with(|| source(file))
            .as_ref()?;
        line_range(table, start, end)
    }

    /// Add `line_start` and `line_end` to every object in `value` that has a `file` and a byte
    /// span and has no `line_start` yet. The byte span is `span` (`[start, end]` or
    /// `{start, end}`), `snapshot_span` (`[start, end]`), or `start` and `end` members. Returns
    /// the number of objects that got lines.
    pub fn annotate(&mut self, value: &mut Value) -> usize {
        match value {
            Value::Array(items) => items.iter_mut().map(|item| self.annotate(item)).sum(),
            Value::Object(object) => {
                // `target` is a byte-span request pointer (`DiscoverTarget`), not a located row;
                // never add `line_start`/`line_end` to it.
                let nested: usize = object
                    .iter_mut()
                    .filter(|(key, _)| key.as_str() != "target")
                    .map(|(_, member)| self.annotate(member))
                    .sum();
                nested + usize::from(self.annotate_object(object))
            }
            _ => 0,
        }
    }

    fn annotate_object(&mut self, object: &mut Map<String, Value>) -> bool {
        if object.contains_key("line_start") {
            return false;
        }
        let Some(file) = object.get("file").and_then(Value::as_str) else {
            return false;
        };
        let Some((start, end)) = byte_span(object) else {
            return false;
        };
        let file = file.to_owned();
        let Some((line_start, line_end)) = self.lines(&file, start, end) else {
            return false;
        };
        object.insert("line_start".to_owned(), Value::from(line_start));
        object.insert("line_end".to_owned(), Value::from(line_end));
        true
    }
}

/// The members whose located objects are no node row (on-point slice 6c, proposal 12, "byte
/// spans only on node rows"): a gap of a coverage claim or of a `declarations_incomplete`
/// sample (`gaps`, slice 6b), the `mod` line of an out-of-line module (`declared_at`), and the
/// origin of a semantic fact (`origins`). A node row keeps its byte span: a discover row, a
/// focal node, a neighbour's `loc`, a pick candidate, a cluster pair's `a` and `b`, a collision's
/// `locations`, a duplicate pair's `other`.
pub const NON_NODE_LOCATIONS: &[&str] = &["gaps", "declared_at", "origins"];

/// On-point slice 6c (proposal 12, "byte spans only on node rows"; slice 6b did it for the gap
/// rows): a located object that is no node row ([`NON_NODE_LOCATIONS`]) and that got its lines
/// gives no byte span: `file`, `line_start` and `line_end` are a target as they are (a file
/// target with lines targets the innermost item of those lines). A `body` block (`show_body`,
/// with its `text`) drops the byte span of its returned part (`bytes`) and of the whole body
/// (`body_bytes`) once it has its lines. An object with no checked line table keeps its span.
/// Returns the number of objects changed.
pub fn drop_non_node_spans(value: &mut Value) -> usize {
    fn drop_span(object: &mut Map<String, Value>, members: &[&str]) -> usize {
        let before = object.len();
        for member in members {
            object.remove(*member);
        }
        usize::from(object.len() < before)
    }
    fn walk(value: &mut Value, non_node: bool) -> usize {
        match value {
            Value::Array(items) => items.iter_mut().map(|item| walk(item, non_node)).sum(),
            Value::Object(object) => {
                let mut changed = 0;
                let lined = object.contains_key("file") && object.contains_key("line_start");
                if non_node && lined {
                    changed += drop_span(object, &["byte_start", "byte_end"]);
                }
                for (key, member) in object.iter_mut() {
                    if key == "body"
                        && let Value::Object(body) = member
                        && body.contains_key("text")
                        && body.contains_key("file")
                        && body.contains_key("line_start")
                    {
                        changed += drop_span(body, &["byte_start", "byte_end"]);
                        if let Some(Value::Object(whole)) = body.get_mut("whole")
                            && whole.contains_key("line_start")
                        {
                            changed += drop_span(whole, &["byte_start", "byte_end"]);
                        }
                    }
                    changed += walk(member, NON_NODE_LOCATIONS.contains(&key.as_str()));
                }
                changed
            }
            _ => 0,
        }
    }
    walk(value, false)
}

/// The byte span of an object: its native v2 `byte_start`/`byte_end` members.
fn byte_span(object: &Map<String, Value>) -> Option<(u32, u32)> {
    pair(object.get("byte_start"), object.get("byte_end"))
}

fn pair(start: Option<&Value>, end: Option<&Value>) -> Option<(u32, u32)> {
    let byte = |value: Option<&Value>| value?.as_u64().and_then(|byte| u32::try_from(byte).ok());
    Some((byte(start)?, byte(end)?))
}

#[cfg(test)]
#[path = "../tests/source_lines_tests.rs"]
mod tests;
