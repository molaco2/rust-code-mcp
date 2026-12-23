use serde::{Deserialize, Serialize};

use super::cluster_stub::ClusterId;
use super::navigate::ViewError;
use rmc_graph_model::NodeId;
use rmc_graph_model::NodeKind;
use rmc_graph_store::OpenedSnapshot;

/// Byte span `[start, end)` in a workspace-relative file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Span {
    start: u32,
    end: u32,
}

impl Span {
    #[must_use]
    pub fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    #[must_use]
    pub fn start(&self) -> u32 {
        self.start
    }

    #[must_use]
    pub fn end(&self) -> u32 {
        self.end
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.start >= self.end
    }
}

/// View-layer visibility parsed from `Node.visibility`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Visibility {
    Public,
    Crate,
    Restricted(String),
    Private,
    Other(String),
}

impl Visibility {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "pub" => Self::Public,
            "pub(crate)" => Self::Crate,
            "private" | "pub(self)" => Self::Private,
            other if other.starts_with("pub(") => Self::Restricted(other.to_string()),
            other => Self::Other(other.to_string()),
        }
    }

    /// The visibility as Rust source writes it (`pub`, `pub(crate)`, `pub(super)`,
    /// `pub(in path)`), or `private`: the one text form of every tool response.
    #[must_use]
    pub fn source_text(&self) -> &str {
        match self {
            Self::Public => "pub",
            Self::Crate => "pub(crate)",
            Self::Restricted(raw) | Self::Other(raw) => raw,
            Self::Private => "private",
        }
    }
}

/// Coarse scale of a context view, derived from its focus location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ContextScale {
    Workspace,
    Crate,
    Module,
    Cluster,
    Item,
    ExternalSymbol,
    Body,
    File,
}

/// A resolved read-view focus.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Location {
    Workspace,
    Crate(NodeId),
    Module(NodeId),
    Cluster(ClusterId),
    Item(NodeId),
    ExternalSymbol(NodeId),
    Body {
        item: NodeId,
        file: String,
        span: Span,
    },
    File {
        file: String,
        span: Option<Span>,
    },
}

impl Location {
    #[must_use]
    pub fn scale(&self) -> ContextScale {
        match self {
            Self::Workspace => ContextScale::Workspace,
            Self::Crate(_) => ContextScale::Crate,
            Self::Module(_) => ContextScale::Module,
            Self::Cluster(_) => ContextScale::Cluster,
            Self::Item(_) => ContextScale::Item,
            Self::ExternalSymbol(_) => ContextScale::ExternalSymbol,
            Self::Body { .. } => ContextScale::Body,
            Self::File { .. } => ContextScale::File,
        }
    }

    #[must_use]
    pub fn node_id(&self) -> Option<NodeId> {
        match self {
            Self::Crate(id) | Self::Module(id) | Self::Item(id) | Self::ExternalSymbol(id) => {
                Some(*id)
            }
            Self::Body { item, .. } => Some(*item),
            Self::Workspace | Self::Cluster(_) | Self::File { .. } => None,
        }
    }

    pub fn from_qualified(snap: &OpenedSnapshot, qualified_name: &str) -> Result<Self, ViewError> {
        let (id, node) = snap
            .lookup_by_qualified_name(qualified_name)?
            .ok_or_else(|| ViewError::Unresolved(qualified_name.to_string()))?;
        match node.kind {
            NodeKind::Workspace => Ok(Self::Workspace),
            NodeKind::Crate => Ok(Self::Crate(id)),
            NodeKind::Module => Ok(Self::Module(id)),
            NodeKind::Item => Ok(Self::Item(id)),
            NodeKind::ExternalSymbol => Ok(Self::ExternalSymbol(id)),
        }
    }

    /// The location of the node that a node-id target names (see
    /// [`rmc_graph_query::resolve::resolve_node_id_target`]).
    pub fn from_node_id(snap: &OpenedSnapshot, text: &str) -> Result<Self, ViewError> {
        let (id, node) = rmc_graph_query::resolve::resolve_node_id_target(snap, text)?
            .map_err(ViewError::NodeIdTarget)?;
        match node.kind {
            NodeKind::Workspace => Ok(Self::Workspace),
            NodeKind::Crate => Ok(Self::Crate(id)),
            NodeKind::Module => Ok(Self::Module(id)),
            NodeKind::Item => Ok(Self::Item(id)),
            NodeKind::ExternalSymbol => Ok(Self::ExternalSymbol(id)),
        }
    }

    pub fn from_file_span(
        snap: &OpenedSnapshot,
        file: &str,
        span: Span,
    ) -> Result<Self, ViewError> {
        if span.is_empty() {
            return Err(ViewError::InvalidSpan(span));
        }
        let Some(entries) = snap.span_index().get(file) else {
            return Ok(Self::File {
                file: file.to_string(),
                span: Some(span),
            });
        };

        let mut candidates: Vec<(u32, u32, NodeId)> = entries
            .iter()
            .copied()
            .filter(|(start, end, _)| *start <= span.start() && *end >= span.end())
            .collect();
        if candidates.is_empty() {
            candidates = entries
                .iter()
                .copied()
                .filter(|(start, end, _)| *start < span.end() && *end > span.start())
                .collect();
        }
        // Preserve `snap.span_index()`'s `(start, is_test, end, id)` production-first ordering on
        // equal spans so navigation agrees with `enclosing_item_for_byte_range`.
        candidates.sort_by_key(|(start, end, _)| (end.saturating_sub(*start), *start, *end));

        let Some(&(start, end, first)) = candidates.first() else {
            return Ok(Self::File {
                file: file.to_string(),
                span: Some(span),
            });
        };
        // The nodes with the smallest covering span can be copies of one declaration (a lib and
        // its `cfg(test)` copy). Take the copy that a qualified-name target takes, so that a
        // file-span target and a name target give the same view (output-9 step 4).
        let txn = snap.read_txn()?;
        let mut same_span = Vec::new();
        for (_, _, id) in candidates
            .iter()
            .take_while(|(s, e, _)| *s == start && *e == end)
        {
            if let Some(node) = txn.node(*id)? {
                same_span.push((*id, node));
            }
        }
        let chosen = if same_span.len() > 1
            && same_span
                .iter()
                .all(|(_, node)| node.qualified_name == same_span[0].1.qualified_name)
        {
            snap.source_equivalent_representative(&txn, &same_span)?
                .map_or(first, |(id, _)| id)
        } else {
            first
        };
        Ok(Self::Item(chosen))
    }

    pub fn parent(&self, snap: &OpenedSnapshot) -> Result<Option<Self>, ViewError> {
        let Some(id) = self.node_id() else {
            return Ok(None);
        };
        let txn = snap.read_txn()?;
        let Some(node) = txn.node(id)? else {
            return Ok(None);
        };
        let Some(parent_id) = node.parent_id else {
            return Ok(None);
        };
        let Some(parent) = txn.node(parent_id)? else {
            return Ok(None);
        };
        Ok(match parent.kind {
            NodeKind::Workspace => Some(Self::Workspace),
            NodeKind::Crate => Some(Self::Crate(parent_id)),
            NodeKind::Module => Some(Self::Module(parent_id)),
            NodeKind::Item => Some(Self::Item(parent_id)),
            NodeKind::ExternalSymbol => None,
        })
    }
}

/// User-facing target that can be resolved against a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NavigationTarget {
    Location(Location),
    QualifiedName(String),
    /// A graph node id: the full 64-digit hex, or a unique prefix of 8 or more hex digits.
    NodeId(String),
    FilePath(String),
    FileSpan {
        file: String,
        span: Span,
    },
    /// A file target by its 1-based lines (on-point slice 6a: a location of any response, with
    /// its `line_start` and `line_end`, can be sent back as a target). With `span`, the lines
    /// must be the lines of that byte span; without it, the target is the text of the lines.
    FileLines {
        file: String,
        line_start: u32,
        line_end: u32,
        span: Option<Span>,
    },
}

impl NavigationTarget {
    pub fn resolve(&self, snap: &OpenedSnapshot) -> Result<Location, ViewError> {
        match self {
            Self::Location(location) => Ok(location.clone()),
            Self::QualifiedName(name) => Location::from_qualified(snap, name),
            Self::NodeId(text) => Location::from_node_id(snap, text),
            Self::FilePath(file) => Ok(Location::File {
                file: file.clone(),
                span: None,
            }),
            Self::FileSpan { file, span } => Location::from_file_span(snap, file, *span),
            Self::FileLines {
                file,
                line_start,
                line_end,
                span,
            } => {
                let span = lines_span(snap, file, *line_start, *line_end, *span)?;
                Location::from_file_span(snap, file, span)
            }
        }
    }
}

/// The byte span of lines `line_start..=line_end` of `file` (the text of those lines, from the
/// snapshot's checked line tables), or `span` when its lines are those lines.
fn lines_span(
    snap: &OpenedSnapshot,
    file: &str,
    line_start: u32,
    line_end: u32,
    span: Option<Span>,
) -> Result<Span, ViewError> {
    let ranges = snap.line_text_ranges(file).map_err(|error| {
        ViewError::InvalidLines(format!(
            "the lines of {file} cannot be read against the snapshot ({error})"
        ))
    })?;
    let count = ranges.len() as u32;
    if line_start == 0 || line_end < line_start || line_end > count {
        return Err(ViewError::InvalidLines(format!(
            "line_start {line_start} and line_end {line_end} are not lines of {file}, which has lines 1 to {count}"
        )));
    }
    let Some(span) = span else {
        let (start, _) = ranges[(line_start - 1) as usize];
        let (_, end) = ranges[(line_end - 1) as usize];
        return Ok(Span::new(start, end.max(start)));
    };
    let starts = snap.line_to_byte(file).map_err(|error| {
        ViewError::InvalidLines(format!(
            "the lines of {file} cannot be read against the snapshot ({error})"
        ))
    })?;
    let line_of = |byte: u32| starts.partition_point(|&offset| offset <= byte) as u32;
    let last = if span.end() > span.start() {
        span.end() - 1
    } else {
        span.start()
    };
    let (first, last) = (line_of(span.start()), line_of(last));
    if (first, last) != (line_start, line_end) {
        return Err(ViewError::InvalidLines(format!(
            "byte_start {} and byte_end {} are lines {first} to {last} of {file}, not line_start {line_start} to line_end {line_end}",
            span.start(),
            span.end()
        )));
    }
    Ok(span)
}

#[cfg(test)]
#[path = "../tests/location_tests.rs"]
mod tests;
