//! The one declaration renderer of `discover` and `observe` (on-point slice 6a, proposal section
//! 12: one signature renderer, one visibility renderer; defects `05 I-2`, `09 I-4`, `09 I-11`,
//! `09 I-17`, `15 I-5`).
//!
//! - **Signature:** the declaration header as the source writes it: visibility, qualifiers, name,
//!   generics with lifetimes and bounds, the `self` receiver, parameters, return type and `where`
//!   clause, on one line, without attributes, docs, body or value. It is read only from a file
//!   that the snapshot's checked line table accepts (the file is the one the spans index). Else a
//!   function gets the graph's signature, rendered with its visibility, name, generics, receiver
//!   and parameters ([`render_function_signature`]); a module gets `mod <name>`.
//! - **Visibility:** the source keyword (`pub`, `pub(crate)`, `pub(super)`,
//!   `pub(in path)`), with `pub(self)` normalized to `private`. An item with
//!   none takes its trait's or enum's visibility when it is a trait item or a
//!   variant, is `inherited` when it is a member of a trait impl, and is
//!   `private` otherwise. A child module (`mod foo;`) with none is `private`;
//!   a crate-root module with none stays `None`.

use std::collections::HashMap;

use rmc_graph_model::{FunctionSignature, GenericBound, ItemKind, Node, NodeKind, Param, SelfKind};
use rmc_graph_query::prelude::SnapshotFunctionsExt;
use rmc_graph_store::OpenedSnapshot;

/// The most bytes of a declaration that are read for its header.
const HEADER_READ_LIMIT: usize = 4096;

/// Renders the declarations of one response; each file is checked once.
pub struct DeclarationRenderer<'a> {
    snap: Option<&'a OpenedSnapshot>,
    allow_source: bool,
    checked: HashMap<String, bool>,
}

impl<'a> DeclarationRenderer<'a> {
    /// A renderer over `snap` that reads declaration headers from checked source files.
    pub fn new(snap: &'a OpenedSnapshot) -> Self {
        Self {
            snap: Some(snap),
            allow_source: true,
            checked: HashMap::new(),
        }
    }

    /// A renderer with no snapshot: the graph forms only.
    pub fn graph_only() -> Self {
        Self {
            snap: None,
            allow_source: false,
            checked: HashMap::new(),
        }
    }

    /// Read headers from source only when `allow` (a caller that knows the snapshot is stale
    /// keeps the graph form).
    pub fn with_source(mut self, allow: bool) -> Self {
        self.allow_source = self.allow_source && allow;
        self
    }

    /// The signature of `node` with the graph signature `function` of a function, if any.
    pub fn signature(
        &mut self,
        node: &Node,
        function: Option<&FunctionSignature>,
    ) -> Option<String> {
        match node.kind {
            NodeKind::Item => self
                .source_header(node)
                .or_else(|| function.map(|signature| render_function_signature(node, signature))),
            NodeKind::Module => Some(match self.visibility(node) {
                Some(visibility) if visibility != "private" => {
                    format!("{visibility} mod {}", node.display_name)
                }
                _ => format!("mod {}", node.display_name),
            }),
            _ => None,
        }
    }

    /// The signature of the node `id`, read from the snapshot (its node and function signature).
    pub fn signature_of(&mut self, id: rmc_graph_model::NodeId) -> Option<String> {
        let snap = self.snap?;
        let node = snap.read_txn().ok()?.node(id).ok()??;
        let function = snap.function_signature(id).ok().flatten();
        self.signature(&node, function.as_ref())
    }

    /// The visibility of the node `id`, read from the snapshot.
    pub fn visibility_of(&mut self, id: rmc_graph_model::NodeId) -> Option<String> {
        let node = self.snap?.read_txn().ok()?.node(id).ok()??;
        self.visibility(&node)
    }

    /// The visibility of `node`, in the one text form.
    pub fn visibility(&mut self, node: &Node) -> Option<String> {
        let parent = self.parent_of(node);
        visibility_with_parent(node, parent.as_ref())
    }

    fn parent_of(&self, node: &Node) -> Option<Node> {
        let snap = self.snap?;
        let parent = node.parent_id?;
        snap.read_txn().ok()?.node(parent).ok()?
    }

    /// The header of `node` read from its source file, when the file is a workspace file the
    /// snapshot's checked line table accepts.
    fn source_header(&mut self, node: &Node) -> Option<String> {
        if !self.allow_source {
            return None;
        }
        let snap = self.snap?;
        let file = node.file.as_deref()?;
        if crate::source_lines::is_expansion_path(file) {
            return None;
        }
        let (start, end) = node.span?;
        let checked = *self
            .checked
            .entry(file.to_owned())
            .or_insert_with(|| snap.line_to_byte(file).is_ok());
        if !checked {
            return None;
        }
        let length = (end.saturating_sub(start) as usize).min(HEADER_READ_LIMIT);
        if length == 0 {
            return None;
        }
        let relative = rmc_workspace_fs::WorkspaceRel::new(file).ok()?;
        let content = snap
            .workspace()
            .read_range_bounded(&relative, u64::from(start), length)
            .ok()?;
        let text = String::from_utf8_lossy(content.bytes());
        declaration_header(&text, node.item_kind)
    }
}

/// Normalizes an explicit Rust visibility string (`pub`, `pub(crate)`,
/// `pub(super)`, `pub(in path)`, `pub(self)`, `pub(in self)`) to the canonical
/// wire form, collapsing internal whitespace, mapping empty text to `None`,
/// and mapping `pub(self)` / `pub(in self)` to `"private"`.
#[must_use]
pub fn normalize_written_visibility(raw: Option<&str>) -> Option<String> {
    let written = raw.map(str::trim).filter(|text| !text.is_empty())?;
    let Some(after_pub) = written.strip_prefix("pub") else {
        return Some(written.to_owned());
    };
    let rest = after_pub.trim_start();
    if rest.is_empty() {
        return Some("pub".to_owned());
    }
    let Some(inner) = rest.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
        return Some(written.to_owned());
    };
    let inner = inner.trim();
    match inner {
        "self" => Some("private".to_owned()),
        "crate" => Some("pub(crate)".to_owned()),
        "super" => Some("pub(super)".to_owned()),
        _ => {
            if let Some(after_in) = inner.strip_prefix("in")
                && after_in.starts_with(char::is_whitespace)
            {
                let path: String = after_in.split_whitespace().collect();
                if path == "self" {
                    return Some("private".to_owned());
                }
                if !path.is_empty() {
                    return Some(format!("pub(in {path})"));
                }
            }
            let compact: String = inner.split_whitespace().collect();
            Some(format!("pub({compact})"))
        }
    }
}

fn visibility_with_parent(node: &Node, parent: Option<&Node>) -> Option<String> {
    if let Some(written) = normalize_written_visibility(node.visibility.as_deref()) {
        return Some(written);
    }
    match node.kind {
        NodeKind::Module => (!is_crate_root_module(node, parent)).then(|| "private".to_owned()),
        NodeKind::Item => {
            if let Some(parent) = parent
                && parent.kind == NodeKind::Item
                && ((parent.item_kind == Some(ItemKind::Enum)
                    && node.item_kind == Some(ItemKind::EnumVariant))
                    || (parent.item_kind == Some(ItemKind::Trait)
                        && !is_trait_impl_member(&node.qualified_name)))
            {
                return Some(
                    normalize_written_visibility(parent.visibility.as_deref())
                        .unwrap_or_else(|| "private".to_owned()),
                );
            }
            if is_trait_impl_member(&node.qualified_name) {
                return Some("inherited".to_owned());
            }
            Some("private".to_owned())
        }
        _ => None,
    }
}

/// Whether `node` is a crate-root module (`parent` is `NodeKind::Crate` or
/// `parent_id == crate_id`), rather than a child `mod foo;` declaration.
fn is_crate_root_module(node: &Node, parent: Option<&Node>) -> bool {
    parent.is_some_and(|parent| parent.kind == NodeKind::Crate)
        || (node.crate_id.is_some() && node.parent_id == node.crate_id)
}

/// Whether `qualified_name` names a member of a trait impl
/// (`m::<Type as Trait>::f`).
fn is_trait_impl_member(qualified_name: &str) -> bool {
    qualified_name.contains('<') && qualified_name.contains(" as ")
}

/// The declaration header of an item whose source starts at `source`: its attributes and doc
/// comments skipped, cut before its body (`{`), its end (`;`), or the value of a `const` or
/// `static` (`=`), with every run of white space and every comment as one space.
pub fn declaration_header(source: &str, item_kind: Option<ItemKind>) -> Option<String> {
    let source = skip_attributes_and_docs(source);
    let cut_at_value = matches!(
        item_kind,
        Some(ItemKind::Const | ItemKind::Static | ItemKind::AssocConst)
    );
    let chars = source.char_indices().collect::<Vec<_>>();
    let mut depth = 0i32;
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let (_, ch) = chars[index];
        let next = chars.get(index + 1).map(|(_, ch)| *ch);
        match ch {
            '/' if next == Some('/') => {
                while index < chars.len() && chars[index].1 != '\n' {
                    index += 1;
                }
                out.push(' ');
                continue;
            }
            '/' if next == Some('*') => {
                index += 2;
                while index + 1 < chars.len()
                    && !(chars[index].1 == '*' && chars[index + 1].1 == '/')
                {
                    index += 1;
                }
                index += 2;
                out.push(' ');
                continue;
            }
            '"' => {
                out.push(ch);
                index += 1;
                while index < chars.len() {
                    let (_, inner) = chars[index];
                    out.push(inner);
                    index += 1;
                    if inner == '\\' && index < chars.len() {
                        out.push(chars[index].1);
                        index += 1;
                    } else if inner == '"' {
                        break;
                    }
                }
                continue;
            }
            '(' | '[' | '<' => depth += 1,
            ')' | ']' => depth -= 1,
            '>' => {
                // `->` and `=>` are arrows, not a closing angle bracket.
                let previous = out.chars().last();
                if !matches!(previous, Some('-' | '=')) {
                    depth -= 1;
                }
            }
            '{' | ';' if depth <= 0 => break,
            '=' if depth <= 0
                && cut_at_value
                && !matches!(next, Some('=' | '>'))
                && !matches!(out.chars().last(), Some('!' | '<' | '>' | '=')) =>
            {
                break;
            }
            _ => {}
        }
        out.push(ch);
        index += 1;
    }
    let header = tidy(&out);
    (!header.is_empty()).then_some(header)
}

/// Skip the outer attributes and doc or line comments before a declaration.
fn skip_attributes_and_docs(mut source: &str) -> &str {
    loop {
        let trimmed = source.trim_start();
        if trimmed.starts_with("//") {
            source = trimmed.split_once('\n').map_or("", |(_, rest)| rest);
            continue;
        }
        if trimmed.starts_with("/*") {
            source = trimmed.split_once("*/").map_or("", |(_, rest)| rest);
            continue;
        }
        if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
            let mut depth = 0i32;
            let mut end = None;
            let mut in_string = false;
            let mut escaped = false;
            for (at, ch) in trimmed.char_indices() {
                if in_string {
                    match (escaped, ch) {
                        (true, _) => escaped = false,
                        (false, '\\') => escaped = true,
                        (false, '"') => in_string = false,
                        _ => {}
                    }
                    continue;
                }
                match ch {
                    '"' => in_string = true,
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(at);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            match end {
                Some(end) => {
                    source = &trimmed[end + 1..];
                    continue;
                }
                None => return "",
            }
        }
        return trimmed;
    }
}

/// One line: white space runs as one space, no space inside brackets, no trailing comma.
fn tidy(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    // A space before `>` closes a multi-line generic list; an arrow (`->`) has no space between
    // its two characters, so it is never matched.
    let out = collapsed
        .replace("( ", "(")
        .replace(" )", ")")
        .replace("[ ", "[")
        .replace(" ]", "]")
        .replace("< ", "<")
        .replace(" >", ">")
        .replace(" ,", ",")
        .replace(",)", ")")
        .replace(",>", ">")
        .replace(",]", "]");
    out.trim().trim_end_matches(',').trim().to_owned()
}

/// The graph form of a function signature: `<visibility> [async ]fn <name><generics>(<self>,
/// <params>)[ -> <return>]`.
pub fn render_function_signature(node: &Node, signature: &FunctionSignature) -> String {
    let visibility = node
        .visibility
        .as_deref()
        .filter(|visibility| !visibility.is_empty())
        .map(|visibility| format!("{visibility} "))
        .unwrap_or_default();
    let async_prefix = if signature.is_async { "async " } else { "" };
    let generics = render_generics(&signature.generics);
    let params = render_function_params(signature);
    let return_type = render_return_type(&signature.return_type);
    format!(
        "{visibility}{async_prefix}fn {}{generics}({params}){return_type}",
        node.display_name
    )
}

fn render_generics(generics: &[GenericBound]) -> String {
    if generics.is_empty() {
        return String::new();
    }
    let rendered = generics
        .iter()
        .map(|generic| {
            if generic.bounds.is_empty() {
                generic.name.clone()
            } else {
                format!("{}: {}", generic.name, generic.bounds.join(" + "))
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("<{rendered}>")
}

fn render_function_params(signature: &FunctionSignature) -> String {
    let mut params = Vec::new();
    if let Some(self_param) = signature.self_param {
        params.push(match self_param {
            SelfKind::Owned => "self".to_string(),
            SelfKind::Ref => "&self".to_string(),
            SelfKind::RefMut => "&mut self".to_string(),
        });
    }
    params.extend(
        signature
            .params
            .iter()
            .enumerate()
            .map(|(idx, param)| render_param(idx, param)),
    );
    params.join(", ")
}

fn render_param(idx: usize, param: &Param) -> String {
    let name = if param.name.is_empty() {
        format!("_arg{idx}")
    } else {
        param.name.clone()
    };
    let ty = if param.ty.trim().is_empty() {
        "()"
    } else {
        param.ty.as_str()
    };
    format!("{name}: {ty}")
}

fn render_return_type(return_type: &str) -> String {
    let trimmed = return_type.trim();
    if trimmed.is_empty() || trimmed == "()" {
        String::new()
    } else {
        format!(" -> {trimmed}")
    }
}

#[cfg(test)]
#[path = "../tests/declaration_tests.rs"]
mod tests;
