//! Body-stripped Rust AST outline renderer for `discover(list_contents, format="outline")`.
//!
//! Parses admitted workspace `.rs` files with `syn` and applies surgical
//! span-based edits so declarations, fields, variants, and key attributes keep
//! exact source fidelity while bodies, doc comments, and large initializers are
//! stripped.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::ops::Range;

use proc_macro2::{Span, TokenStream, TokenTree};
use rmc_graph_store::OpenedSnapshot;
use syn::spanned::Spanned;
use syn::{Attribute, Field, Fields, ImplItem, Item, Meta, TraitItem, Visibility};

use crate::navigate::ViewError;

/// Default maximum byte budget for a rendered Rust AST outline (`32 KiB`).
pub const DEFAULT_OUTLINE_MAX_BYTES: usize = 32_768;

const MAX_INLINE_INIT_BYTES: usize = 60;
const KEPT_ATTRS: &[&str] = &[
    "allow",
    "cfg",
    "cfg_attr",
    "derive",
    "macro_export",
    "must_use",
    "non_exhaustive",
    "repr",
    "serde",
];

/// Options controlling body-stripped Rust AST outline rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustOutlineOptions {
    pub pub_only: bool,
    pub include_tests: bool,
    pub max_bytes: usize,
}

impl Default for RustOutlineOptions {
    fn default() -> Self {
        Self {
            pub_only: false,
            include_tests: false,
            max_bytes: DEFAULT_OUTLINE_MAX_BYTES,
        }
    }
}

/// Multi-file body-stripped Rust AST outline result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedOutline {
    pub text: String,
    pub files_included: usize,
    pub files_total: usize,
    pub truncated: bool,
    pub parse_fallbacks: Vec<String>,
}

/// Render a deterministic body-stripped Rust AST outline for a single source file.
///
/// # Errors
///
/// Returns [`syn::Error`] when `src` cannot be parsed as a Rust source file.
pub fn render_rust_file_outline(
    rel_path: &str,
    src: &str,
    options: &RustOutlineOptions,
) -> Result<String, syn::Error> {
    let parsed = syn::parse_file(src)?;
    let header = format!("// === {rel_path} ({} lines) ===", src.lines().count());
    if !options.include_tests && is_test_item(&parsed.attrs) {
        return Ok(header);
    }
    let private_names = collect_private_names(&parsed.items);
    let mut sections = vec![header];
    let mut patcher = Patcher {
        src,
        options,
        edits: Vec::new(),
    };
    for item in &parsed.items {
        patcher.edits.clear();
        if patcher.visit_item(item, &private_names) {
            let rendered = patcher.apply(item.span());
            if !rendered.is_empty() {
                sections.push(rendered);
            }
        }
    }
    Ok(sections.join("\n"))
}

/// Render a deterministic, deduplicated, path-sorted body-stripped Rust AST
/// outline across admitted workspace-relative files in `snap`.
///
/// Unreadable, non-UTF-8, oversized, or unparseable files never abort the
/// outline; each is recorded in [`RenderedOutline::parse_fallbacks`] with a
/// single fallback comment line.
///
/// # Errors
///
/// Currently infallible for admitted snapshots; returns [`ViewError`] for
/// forward compatibility with snapshot view operations.
pub fn render_rust_outline(
    snap: &OpenedSnapshot,
    rel_files: &[String],
    options: &RustOutlineOptions,
) -> Result<RenderedOutline, ViewError> {
    let mut unique: Vec<&str> = rel_files.iter().map(String::as_str).collect();
    unique.sort_unstable();
    unique.dedup();

    let mut out = RenderedOutline {
        text: String::new(),
        files_included: 0,
        files_total: unique.len(),
        truncated: false,
        parse_fallbacks: Vec::new(),
    };
    for rel_path in unique {
        let syn_fb = || format!("// {rel_path}: syn parse fallback (use workspace(read))");
        let read_fb = || format!("// {rel_path}: read fallback (use workspace(read))");
        let (section, is_fb) = match crate::body::read_workspace_text(snap, rel_path) {
            Ok(Some(src)) => render_rust_file_outline(rel_path, &src, options)
                .map_or_else(|_| (syn_fb(), true), |ok| (ok, false)),
            Ok(None) | Err(_) => (read_fb(), true),
        };
        let sep = if out.text.is_empty() { "" } else { "\n\n" };
        let mut included_file = true;
        if out.text.len() + sep.len() + section.len() <= options.max_bytes {
            let _ = write!(out.text, "{sep}{section}");
        } else {
            out.truncated = true;
            if out.files_included > 0 {
                break;
            }
            let (truncated_text, included_any) = truncate_lines(&section, options.max_bytes);
            out.text = truncated_text;
            included_file = included_any;
        }
        if included_file {
            out.files_included += 1;
            if is_fb {
                out.parse_fallbacks.push(rel_path.to_owned());
            }
        }
        if out.truncated {
            break;
        }
    }
    Ok(out)
}

fn truncate_lines(section: &str, max_bytes: usize) -> (String, bool) {
    const NOTICE: &str = "// ... (truncated at max_bytes)";
    let reserve = usize::from(max_bytes > NOTICE.len() + 1) * (NOTICE.len() + 1);
    let mut out = String::new();
    for line in section.lines() {
        let sep = if out.is_empty() { "" } else { "\n" };
        if out.len() + sep.len() + line.len() > max_bytes.saturating_sub(reserve) {
            break;
        }
        let _ = write!(out, "{sep}{line}");
    }
    let included_any = !out.is_empty();
    if reserve > 0 && included_any {
        let _ = write!(out, "\n{NOTICE}");
    } else if !included_any && max_bytes >= NOTICE.len() {
        out.push_str(NOTICE);
    }
    (out, included_any)
}

fn is_kept_attr(attr: &Attribute) -> bool {
    matches!(attr.style, syn::AttrStyle::Outer)
        && attr
            .path()
            .segments
            .last()
            .is_some_and(|seg| KEPT_ATTRS.iter().any(|&name| seg.ident == name))
}

fn cfg_has_test(ts: TokenStream) -> bool {
    let mut iter = ts.into_iter();
    while let Some(tt) = iter.next() {
        match tt {
            TokenTree::Ident(id) if id == "not" => drop(iter.next()),
            TokenTree::Ident(id) if id == "test" => return true,
            TokenTree::Group(g) if cfg_has_test(g.stream()) => return true,
            _ => {}
        }
    }
    false
}

fn is_test_item(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().segments.last().is_some_and(|s| s.ident == "test")
            || matches!(&a.meta, Meta::List(l) if l.path.is_ident("cfg") && cfg_has_test(l.tokens.clone()))
    })
}

fn is_public(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
        || matches!(vis, Visibility::Restricted(r) if !r.path.is_ident("self"))
}

fn collect_private_names(items: &[Item]) -> HashSet<String> {
    let mut private = HashSet::new();
    for item in items {
        let ident = match item {
            Item::Struct(s) if !is_public(&s.vis) => Some(&s.ident),
            Item::Enum(e) if !is_public(&e.vis) => Some(&e.ident),
            Item::Union(u) if !is_public(&u.vis) => Some(&u.ident),
            Item::Type(t) if !is_public(&t.vis) => Some(&t.ident),
            Item::Trait(t) if !is_public(&t.vis) => Some(&t.ident),
            _ => None,
        };
        if let Some(id) = ident {
            private.insert(id.to_string());
        }
    }
    private
}

fn single_segment_ident(path: &syn::Path) -> Option<&syn::Ident> {
    (path.leading_colon.is_none() && path.segments.len() == 1).then(|| &path.segments[0].ident)
}

fn self_type_head_ident(ty: &syn::Type) -> Option<&syn::Ident> {
    match ty {
        syn::Type::Path(p) if p.qself.is_none() => single_segment_ident(&p.path),
        syn::Type::Reference(r) => self_type_head_ident(&r.elem),
        syn::Type::Group(g) => self_type_head_ident(&g.elem),
        syn::Type::Paren(p) => self_type_head_ident(&p.elem),
        _ => None,
    }
}

struct Patcher<'a> {
    src: &'a str,
    options: &'a RustOutlineOptions,
    edits: Vec<(usize, usize, String)>,
}

impl Patcher<'_> {
    fn keep(&self, vis: Option<&Visibility>, attrs: &[Attribute]) -> bool {
        vis.is_none_or(|v| !self.options.pub_only || is_public(v))
            && (self.options.include_tests || !is_test_item(attrs))
    }

    fn strip_attrs(&mut self, attrs: &[Attribute]) {
        for attr in attrs.iter().filter(|a| !is_kept_attr(a)) {
            let r = attr.span().byte_range();
            self.edits.push((r.start, r.end, String::new()));
        }
    }

    fn patch_tagged(&mut self, attrs: &[Attribute], full: Span, range: Range<usize>, prefix: &str) {
        self.strip_attrs(attrs);
        let raw = attrs
            .iter()
            .rfind(|a| matches!(a.style, syn::AttrStyle::Outer))
            .map_or(full.byte_range().start, |a| a.span().byte_range().end);
        let tail = self.src.get(raw..full.byte_range().end).unwrap_or("");
        let decl_lo = raw + (tail.len() - tail.trim_start().len());
        let skipped = self.src.get(full.byte_range().start..decl_lo).unwrap_or("");
        let decl_line = full.start().line + skipped.bytes().filter(|&b| b == b'\n').count();
        let start = attrs
            .iter()
            .filter(|a| is_kept_attr(a))
            .map(|a| a.span().start().line)
            .min()
            .map_or(decl_line, |first| first.min(decl_line));
        let rest = self.src.get(range.end..).unwrap_or("");
        let eol = rest.find('\n').map_or(rest, |i| &rest[..i]);
        let nl = if eol.trim().is_empty() { "" } else { "\n" };
        let tag = format!("{prefix} // #L{start}-L{}{nl}", full.end().line);
        self.edits.push((range.start, range.end, tag));
    }

    fn tag_end(&mut self, attrs: &[Attribute], full: Span) {
        let end = full.byte_range().end;
        self.patch_tagged(attrs, full, end..end, "");
    }

    fn tag_open(&mut self, attrs: &[Attribute], full: Span, brace: syn::token::Brace) {
        let at = brace.span.open().byte_range().end;
        self.patch_tagged(attrs, full, at..at, "");
    }

    fn elide(&mut self, attrs: &[Attribute], full: Span, block: Span) {
        self.patch_tagged(attrs, full, block.byte_range(), "{ ... }");
    }

    fn delete(&mut self, span: Span, comma: bool) {
        let r = span.byte_range();
        let end = r.end + usize::from(comma && self.src.as_bytes().get(r.end) == Some(&b','));
        self.edits.push((r.start, end, String::new()));
    }

    fn edit_const(&mut self, attrs: &[Attribute], full: Span, expr: Option<Span>) {
        if let Some(es) = expr {
            let r = es.byte_range();
            let text = self.src.get(r.clone()).unwrap_or("");
            if text.len() > MAX_INLINE_INIT_BYTES || text.contains('\n') {
                self.edits.push((r.start, r.end, "...".to_owned()));
            }
        }
        self.tag_end(attrs, full);
    }

    fn edit_fields<'a>(&mut self, fields: impl IntoIterator<Item = &'a Field>) {
        for field in fields {
            if !self.keep(None, &field.attrs) {
                self.delete(field.span(), true);
            } else {
                self.strip_attrs(&field.attrs);
            }
        }
    }

    fn visit_item(&mut self, item: &Item, private_names: &HashSet<String>) -> bool {
        match item {
            Item::Mod(m) if self.keep(Some(&m.vis), &m.attrs) => self.visit_mod(m),
            Item::Use(u) if is_public(&u.vis) && self.keep(None, &u.attrs) => {
                self.tag_end(&u.attrs, u.span());
            }
            Item::Struct(st) if self.keep(Some(&st.vis), &st.attrs) => {
                self.edit_fields(&st.fields);
                match &st.fields {
                    Fields::Named(f) => self.tag_open(&st.attrs, st.span(), f.brace_token),
                    _ => self.tag_end(&st.attrs, st.span()),
                }
            }
            Item::Union(un) if self.keep(Some(&un.vis), &un.attrs) => {
                self.edit_fields(&un.fields.named);
                self.tag_open(&un.attrs, un.span(), un.fields.brace_token);
            }
            Item::Enum(en) if self.keep(Some(&en.vis), &en.attrs) => self.visit_enum(en),
            Item::Fn(f) if self.keep(Some(&f.vis), &f.attrs) => {
                self.elide(&f.attrs, f.span(), f.block.span());
            }
            Item::Type(t) if self.keep(Some(&t.vis), &t.attrs) => self.tag_end(&t.attrs, t.span()),
            Item::Const(c) if self.keep(Some(&c.vis), &c.attrs) => {
                self.edit_const(&c.attrs, c.span(), Some(c.expr.span()));
            }
            Item::Static(st) if self.keep(Some(&st.vis), &st.attrs) => {
                self.edit_const(&st.attrs, st.span(), Some(st.expr.span()));
            }
            Item::Trait(tr) if self.keep(Some(&tr.vis), &tr.attrs) => self.visit_trait(tr),
            Item::Impl(im) if self.keep(None, &im.attrs) => {
                return self.visit_impl(im, private_names);
            }
            Item::Macro(mac) if mac.ident.is_some() && self.keep(None, &mac.attrs) => {
                return self.visit_macro(mac);
            }
            _ => return false,
        }
        true
    }

    fn visit_mod(&mut self, m: &syn::ItemMod) {
        if let Some((brace, body)) = &m.content {
            self.tag_open(&m.attrs, m.span(), *brace);
            let inner_private = collect_private_names(body);
            for inner in body {
                if !self.visit_item(inner, &inner_private) {
                    self.delete(inner.span(), false);
                }
            }
        } else {
            self.tag_end(&m.attrs, m.span());
        }
    }

    fn visit_enum(&mut self, en: &syn::ItemEnum) {
        self.tag_open(&en.attrs, en.span(), en.brace_token);
        for v in &en.variants {
            if !self.keep(None, &v.attrs) {
                self.delete(v.span(), true);
            } else {
                self.strip_attrs(&v.attrs);
                self.edit_fields(&v.fields);
            }
        }
    }

    fn visit_macro(&mut self, mac: &syn::ItemMacro) -> bool {
        if self.options.pub_only && !mac.attrs.iter().any(|a| a.path().is_ident("macro_export")) {
            return false;
        }
        let open = mac.mac.delimiter.span().open().byte_range().start;
        let range = open..mac.span().byte_range().end;
        self.patch_tagged(&mac.attrs, mac.span(), range, "{ ... }");
        true
    }

    fn visit_trait(&mut self, tr: &syn::ItemTrait) {
        self.tag_open(&tr.attrs, tr.span(), tr.brace_token);
        for member in &tr.items {
            match member {
                TraitItem::Fn(m) if self.keep(None, &m.attrs) => match &m.default {
                    Some(b) => self.elide(&m.attrs, m.span(), b.span()),
                    None => self.tag_end(&m.attrs, m.span()),
                },
                TraitItem::Type(t) if self.keep(None, &t.attrs) => self.tag_end(&t.attrs, t.span()),
                TraitItem::Const(c) if self.keep(None, &c.attrs) => {
                    let expr = c.default.as_ref().map(|(_, e)| e.span());
                    self.edit_const(&c.attrs, c.span(), expr);
                }
                _ => self.delete(member.span(), false),
            }
        }
    }

    fn visit_impl(&mut self, im: &syn::ItemImpl, private_names: &HashSet<String>) -> bool {
        let is_trait = im.trait_.is_some();
        if self.options.pub_only {
            let private_self = self_type_head_ident(&im.self_ty)
                .is_some_and(|id| private_names.contains(&id.to_string()));
            let private_trait = im
                .trait_
                .as_ref()
                .and_then(|(_, path, _)| single_segment_ident(path))
                .is_some_and(|id| private_names.contains(&id.to_string()));
            if private_self || private_trait {
                return false;
            }
        }
        let (before, mut kept) = (self.edits.len(), 0usize);
        self.tag_open(&im.attrs, im.span(), im.brace_token);
        for member in &im.items {
            let vis = |v| (!is_trait).then_some(v);
            match member {
                ImplItem::Fn(m) if self.keep(vis(&m.vis), &m.attrs) => {
                    kept += 1;
                    self.elide(&m.attrs, m.span(), m.block.span());
                }
                ImplItem::Type(t) if self.keep(vis(&t.vis), &t.attrs) => {
                    kept += 1;
                    self.tag_end(&t.attrs, t.span());
                }
                ImplItem::Const(c) if self.keep(vis(&c.vis), &c.attrs) => {
                    kept += 1;
                    self.edit_const(&c.attrs, c.span(), Some(c.expr.span()));
                }
                _ => self.delete(member.span(), false),
            }
        }
        if !is_trait && self.options.pub_only && kept == 0 {
            self.edits.truncate(before);
            return false;
        }
        true
    }

    fn apply(&mut self, span: Span) -> String {
        let range = span.byte_range();
        self.edits.sort_by_key(|(start, end, _)| (*start, *end));
        let (mut patched, mut cursor) = (String::with_capacity(range.len()), range.start);
        for (start, end, replacement) in self.edits.drain(..) {
            let lo = start.max(cursor).min(range.end);
            let hi = end.max(lo).min(range.end);
            patched.push_str(&self.src[cursor..lo]);
            patched.push_str(&replacement);
            cursor = hi;
        }
        patched.push_str(&self.src[cursor..range.end]);
        patched
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
#[path = "../tests/rust_outline-tests.rs"]
mod tests;
