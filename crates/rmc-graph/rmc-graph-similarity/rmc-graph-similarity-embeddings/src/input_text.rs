//! Renders source declarations and signatures and applies text-token budgets.

use rmc_graph_model::{
    FunctionSignature, GenericBound, ItemKind, Node, NodeKind, Param, SelfKind, StaticMetadata,
};

pub(super) fn split_identifier_words(raw: &str) -> String {
    let mut words = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut idx = 0usize;
    while idx < chars.len() {
        let ch = chars[idx];
        // Skip Rust lifetime tokens such as `'a` or `'snap` inside generic qualified names.
        if ch == '\'' {
            idx += 1;
            while idx < chars.len() && (chars[idx].is_alphanumeric() || chars[idx] == '_') {
                idx += 1;
            }
            continue;
        }
        if !ch.is_alphanumeric() {
            idx += 1;
            continue;
        }
        let start = idx;
        while idx < chars.len() && chars[idx].is_alphanumeric() {
            idx += 1;
        }
        push_camel_words(&chars[start..idx], &mut words);
    }
    words.join(" ")
}

fn push_camel_words(segment: &[char], out: &mut Vec<String>) {
    if segment.is_empty() {
        return;
    }
    let mut word_start = 0usize;
    for i in 1..segment.len() {
        let prev = segment[i - 1];
        let curr = segment[i];
        let next = segment.get(i + 1).copied();
        let lower_or_digit_to_upper =
            curr.is_uppercase() && (prev.is_lowercase() || prev.is_ascii_digit());
        let acronym_end =
            prev.is_uppercase() && curr.is_uppercase() && next.is_some_and(char::is_lowercase);
        if lower_or_digit_to_upper || acronym_end {
            push_lowercase_word(&segment[word_start..i], out);
            word_start = i;
        }
    }
    push_lowercase_word(&segment[word_start..], out);
}

fn push_lowercase_word(chars: &[char], out: &mut Vec<String>) {
    if chars.is_empty() {
        return;
    }
    let word: String = chars.iter().flat_map(|ch| ch.to_lowercase()).collect();
    if !word.is_empty() {
        out.push(word);
    }
}

pub(super) fn render_attribute_context(attributes: &[String]) -> Vec<String> {
    let docs = attributes
        .iter()
        .filter(|attr| is_doc_attr(attr))
        .map(String::as_str)
        .collect::<Vec<_>>();
    let attrs = attributes
        .iter()
        .filter(|attr| !is_doc_attr(attr))
        .map(String::as_str)
        .collect::<Vec<_>>();

    let mut lines = Vec::new();
    if !docs.is_empty() {
        lines.push("docs:".to_string());
        lines.extend(docs.into_iter().map(str::to_string));
    }
    if !attrs.is_empty() {
        lines.push("attributes:".to_string());
        lines.extend(attrs.into_iter().map(str::to_string));
    }
    lines
}

pub(super) fn render_function_signature(node: &Node, signature: &FunctionSignature) -> String {
    let visibility = visibility_prefix(node.visibility.as_deref());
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
    let ty = if param.ty.is_empty() {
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

pub(super) fn render_static_metadata(node: &Node, metadata: &StaticMetadata) -> String {
    let visibility = visibility_prefix(node.visibility.as_deref());
    let mutability = if metadata.is_mut { "mut " } else { "" };
    let ty = if metadata.type_string.trim().is_empty() {
        "()"
    } else {
        metadata.type_string.as_str()
    };
    format!("{visibility}static {mutability}{}: {ty}", node.display_name)
}

pub(super) fn source_callable_signature(source: &str) -> Option<String> {
    let source = strip_leading_attrs_docs(source.trim()).trim();
    if source.is_empty() {
        return None;
    }
    if let Some(open_brace) = source.find('{') {
        return Some(source[..open_brace].trim().to_string());
    }
    if let Some(semi) = source.find(';') {
        return Some(source[..=semi].trim().to_string());
    }
    source.lines().next().map(|line| line.trim().to_string())
}

pub(super) fn declaration_summary(source: &str) -> String {
    let source = strip_leading_attrs_docs(source.trim()).trim();
    if source.is_empty() {
        return String::new();
    }
    if let Some(open_brace) = source.find('{') {
        let prefix = source[..=open_brace].trim_end();
        return format!("{prefix} ... }}");
    }
    if let Some(semi) = source.find(';') {
        return source[..=semi].trim().to_string();
    }
    source.lines().next().unwrap_or(source).trim().to_string()
}

pub(super) fn value_declaration_summary(node: &Node, source: &str) -> String {
    if node.item_kind == Some(ItemKind::EnumVariant) {
        return node.display_name.clone();
    }
    declaration_summary(source)
}

pub(super) fn value_declaration_summary_for_child(source: &str) -> String {
    declaration_summary(source)
}

fn strip_leading_attrs_docs(text: &str) -> &str {
    let mut idx = 0;
    loop {
        idx += leading_whitespace_len(&text[idx..]);
        let rest = &text[idx..];
        if rest.starts_with("///") || rest.starts_with("//!") {
            idx += rest.find('\n').map(|pos| pos + 1).unwrap_or(rest.len());
            continue;
        }
        if rest.starts_with("/**") || rest.starts_with("/*!") {
            let Some(end) = rest.find("*/") else {
                return "";
            };
            idx += end + 2;
            continue;
        }
        if rest.starts_with("#[") {
            let Some(end) = outer_attr_len(rest) else {
                break;
            };
            idx += end;
            continue;
        }
        break;
    }
    &text[idx..]
}

fn leading_whitespace_len(text: &str) -> usize {
    text.char_indices()
        .find_map(|(idx, ch)| (!ch.is_whitespace()).then_some(idx))
        .unwrap_or(text.len())
}

fn outer_attr_len(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in text.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx + ch.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

fn is_doc_attr(attr: &str) -> bool {
    let trimmed = attr.trim_start();
    trimmed.starts_with("///")
        || trimmed.starts_with("//!")
        || trimmed.starts_with("/**")
        || trimmed.starts_with("/*!")
}

fn visibility_prefix(visibility: Option<&str>) -> String {
    match visibility {
        Some("pub(self)") | None => String::new(),
        Some(vis) => format!("{vis} "),
    }
}

pub(super) fn parent_context_label(node: &Node) -> String {
    match node.kind {
        NodeKind::Workspace => "workspace".to_string(),
        NodeKind::Crate => format!("crate {}", node.qualified_name),
        NodeKind::Module => format!("module {}", node.qualified_name),
        NodeKind::Item => format!("{} {}", item_kind_name(node.item_kind), node.qualified_name),
        NodeKind::ExternalSymbol => format!("external {}", node.qualified_name),
    }
}

pub(super) fn node_kind_name(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Workspace => "Workspace",
        NodeKind::Crate => "Crate",
        NodeKind::Module => "Module",
        NodeKind::Item => "Item",
        NodeKind::ExternalSymbol => "ExternalSymbol",
    }
}

pub(super) fn item_kind_name(kind: Option<ItemKind>) -> &'static str {
    match kind {
        Some(ItemKind::Function) => "Function",
        Some(ItemKind::Struct) => "Struct",
        Some(ItemKind::Enum) => "Enum",
        Some(ItemKind::Union) => "Union",
        Some(ItemKind::Trait) => "Trait",
        Some(ItemKind::TypeAlias) => "TypeAlias",
        Some(ItemKind::ForeignType) => "ForeignType",
        Some(ItemKind::Const) => "Const",
        Some(ItemKind::Static) => "Static",
        Some(ItemKind::AssocFunction) => "AssocFunction",
        Some(ItemKind::AssocConst) => "AssocConst",
        Some(ItemKind::AssocType) => "AssocType",
        Some(ItemKind::Method) => "Method",
        Some(ItemKind::EnumVariant) => "EnumVariant",
        Some(ItemKind::MacroDef) => "MacroDef",
        None => "None",
    }
}

pub(super) fn compare_nodes_by_source(a: &Node, b: &Node) -> std::cmp::Ordering {
    node_source_key(a)
        .cmp(&node_source_key(b))
        .then_with(|| a.qualified_name.cmp(&b.qualified_name))
        .then_with(|| a.display_name.cmp(&b.display_name))
}

fn node_source_key(node: &Node) -> (&str, u32, u32) {
    let file = node.file.as_deref().unwrap_or("");
    let (start, end) = node.span.unwrap_or((u32::MAX, u32::MAX));
    (file, start, end)
}

pub(super) fn estimate_tokens(text: &str) -> usize {
    let chars = text.chars().count();
    let char_estimate = chars.saturating_add(3) / 4;
    let word_estimate = text.split_whitespace().count();
    char_estimate.max(word_estimate).max(1)
}

pub(super) fn estimated_split_total(raw_estimate: usize, max_len: usize) -> u16 {
    let parts = raw_estimate.saturating_add(max_len.saturating_sub(1)) / max_len.max(1);
    parts.max(1).min(u16::MAX as usize) as u16
}

pub(super) fn truncate_to_estimated_tokens(text: &str, max_len: usize) -> String {
    let max_len = max_len.max(1);
    let char_budget = max_len.saturating_mul(4);
    let mut words = 0usize;
    let mut in_word = false;
    let mut end = 0usize;

    for (idx, ch) in text.char_indices() {
        if idx >= char_budget {
            break;
        }
        if ch.is_whitespace() {
            in_word = false;
        } else if !in_word {
            if words >= max_len {
                break;
            }
            words += 1;
            in_word = true;
        }
        end = idx + ch.len_utf8();
    }

    text[..end].trim_end().to_string()
}

pub(super) fn split_by_estimated_tokens(text: &str, max_len: usize) -> Vec<String> {
    if estimate_tokens(text) <= max_len {
        return vec![text.to_string()];
    }

    let mut parts = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let part = truncate_to_estimated_tokens(rest, max_len);
        if part.is_empty() {
            break;
        }
        let consumed = part.len();
        parts.push(part);
        rest = rest[consumed..].trim_start();
    }
    if parts.is_empty() {
        parts.push(truncate_to_estimated_tokens(text, max_len));
    }
    parts
}

#[cfg(test)]
#[path = "../tests/input_text_tests.rs"]
mod tests;
