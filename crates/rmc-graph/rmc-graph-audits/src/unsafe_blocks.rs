use anyhow::Result;
use rmc_graph_query::model::{UnsafeAuditFinding, UnsafeAuditOutput, UnsafeKind};
use rmc_graph_store::OpenedSnapshot;
use syn::visit::{self, Visit};

use crate::syntax::{
    AuditContext, AuditLoadOptions, AuditSource, SOURCE_AUDIT_CAPABILITIES, WorkerAuditView,
    default_audit_workers, macro_argument_expressions, parallel_map_ordered_with_workers,
    parse_audit_file_if_relevant, span_u32,
};

/// Co-located sort order label for [`run`] (`15 I-13`).
pub const ORDER_BY: &str = "file_then_span";

/// Sound syntactic pre-filter for [`UnsafeVisitor`]: every `unsafe` block, fn, trait, impl, or
/// macro argument expression requires the literal ASCII Rust keyword `unsafe` in source text.
pub(crate) fn source_may_contain_unsafe(text: &str) -> bool {
    text.contains("unsafe")
}

/// Output-9 step 5: `admitted` narrows the read to the compilations of a role filter, and
/// `skip_test_fns` leaves out the `unsafe` syntax in `#[cfg(test)]` code, as the other source
/// scans do.
pub(crate) fn run(
    snap: &OpenedSnapshot,
    crate_filter: Option<rmc_graph_model::NodeId>,
    admitted: Option<&std::collections::BTreeSet<rmc_graph_model::NodeId>>,
    skip_test_fns: bool,
) -> Result<UnsafeAuditOutput> {
    run_with_workers(
        snap,
        crate_filter,
        admitted,
        skip_test_fns,
        default_audit_workers(),
    )
}

pub(crate) fn run_with_workers(
    snap: &OpenedSnapshot,
    crate_filter: Option<rmc_graph_model::NodeId>,
    admitted: Option<&std::collections::BTreeSet<rmc_graph_model::NodeId>>,
    skip_test_fns: bool,
    max_workers: usize,
) -> Result<UnsafeAuditOutput> {
    // This reports explicit unsafe syntax, not implicit unsafe calls or drop behavior.
    let mut context = AuditContext::load_admitted_with(
        snap,
        crate_filter,
        admitted,
        SOURCE_AUDIT_CAPABILITIES,
        AuditLoadOptions::SYNTAX_SCAN,
    )?;
    run_on_context_with_workers(&mut context, skip_test_fns, max_workers)
}

pub(crate) fn run_on_context_with_workers(
    context: &mut AuditContext<'_>,
    skip_test_fns: bool,
    max_workers: usize,
) -> Result<UnsafeAuditOutput> {
    let per_file = parallel_map_ordered_with_workers(
        &context.sources,
        max_workers,
        || context.worker_view(),
        |worker, source| {
            let mut dynamic = Vec::new();
            let may_match = source_may_contain_unsafe(&source.text);
            let Some(file) =
                parse_audit_file_if_relevant(source, skip_test_fns, may_match, &mut dynamic)
            else {
                return Ok((Vec::new(), dynamic));
            };
            let mut visitor = UnsafeVisitor {
                context,
                worker,
                source,
                skip_test_fns,
                findings: Vec::new(),
            };
            visitor.visit_file(&file);
            let file_findings = visitor.findings;
            worker.take_error()?;
            Ok((file_findings, dynamic))
        },
    )?;
    let mut findings = Vec::new();
    let mut dynamic = Vec::new();
    for (file_findings, file_uncertainties) in per_file {
        findings.extend(file_findings);
        dynamic.extend(file_uncertainties);
    }
    context.extend_uncertainties(dynamic);
    // On-point slice 5: a block that the scan read in a macro argument of a workspace file and
    // that a stored expansion of the same call also holds is one finding, the call-site row.
    let macro_sites = findings
        .iter()
        .filter(|finding| finding.macro_output.is_some())
        .map(|finding| (finding.file.clone(), finding.span, finding.kind))
        .collect::<Vec<_>>();
    findings.retain(|finding| {
        finding.macro_output.is_some()
            || !macro_sites.iter().any(|(file, (start, end), kind)| {
                *file == finding.file
                    && *kind == finding.kind
                    && *start <= finding.span.0
                    && finding.span.1 <= *end
            })
    });
    findings.sort_by(|left, right| {
        left.file
            .cmp(&right.file)
            .then_with(|| left.span.cmp(&right.span))
            .then_with(|| left.kind.cmp(&right.kind))
    });
    Ok(UnsafeAuditOutput {
        findings,
        uncertainties: std::mem::take(&mut context.uncertainties),
    })
}

struct UnsafeVisitor<'a, 'ctx> {
    context: &'a AuditContext<'ctx>,
    worker: &'a mut WorkerAuditView<'ctx>,
    source: &'a AuditSource,
    skip_test_fns: bool,
    findings: Vec<UnsafeAuditFinding>,
}

impl UnsafeVisitor<'_, '_> {
    fn push_finding(&mut self, kind: UnsafeKind, span: (u32, u32)) {
        let slice = self
            .source
            .text
            .get(span.0 as usize..span.1 as usize)
            .unwrap_or("");
        let line_count = slice.matches('\n').count() as u32 + 1;
        // Output-9 step 5: `unsafe` syntax in the output of a macro call is reported at the
        // workspace call site of the macro (with the stored expansion in `macro_output`): the
        // expansion file has no lines, and its items often have no node.
        if let Some((call_file, start, end)) = &self.source.call_site {
            let (enclosing_function, enclosing_function_name) =
                self.worker.enclosing_function(call_file, *start, *end);
            if self.skip_test_fns && self.worker.enclosed_by_cfg_test(enclosing_function) {
                return;
            }
            let has_safety_comment = self
                .context
                .sources
                .binary_search_by(|source| source.path.as_str().cmp(call_file.as_str()))
                .ok()
                .is_some_and(|index| {
                    has_safety_comment_in_preceding_lines(
                        &self.context.sources[index].text,
                        *start as usize,
                    )
                });
            let finding = UnsafeAuditFinding {
                kind,
                file: call_file.clone(),
                span: (*start, *end),
                line_count,
                enclosing_function: enclosing_function.map(|id| id.to_hex()),
                enclosing_function_name,
                target_kind: self.source.target_kind.clone(),
                has_safety_comment,
                macro_output: Some(self.source.path.clone()),
            };
            // One row for each kind of `unsafe` syntax in one macro call output.
            if !self.findings.iter().any(|kept| {
                kept.kind == finding.kind
                    && kept.file == finding.file
                    && kept.span == finding.span
                    && kept.macro_output == finding.macro_output
            }) {
                self.findings.push(finding);
            }
            return;
        }
        let (enclosing_function, enclosing_function_name) =
            self.worker
                .enclosing_function(&self.source.path, span.0, span.1);
        if self.skip_test_fns && self.worker.enclosed_by_cfg_test(enclosing_function) {
            return;
        }
        self.findings.push(UnsafeAuditFinding {
            kind,
            file: self.source.path.clone(),
            span,
            line_count,
            enclosing_function: enclosing_function.map(|id| id.to_hex()),
            enclosing_function_name,
            target_kind: self.source.target_kind.clone(),
            has_safety_comment: has_safety_comment_in_preceding_lines(
                &self.source.text,
                span.0 as usize,
            ),
            macro_output: None,
        });
    }
}

impl<'ast> Visit<'ast> for UnsafeVisitor<'_, '_> {
    /// On-point slice 5 (defect `06 I-6`): `unsafe` in a macro argument
    /// (`assert_eq!(unsafe { .. }, ..)`) is read: the arguments are parsed as expressions.
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        for expression in macro_argument_expressions(mac) {
            self.visit_expr(&expression);
        }
        visit::visit_macro(self, mac);
    }

    fn visit_expr_unsafe(&mut self, expression: &'ast syn::ExprUnsafe) {
        if let Some(span) = span_u32(expression) {
            self.push_finding(UnsafeKind::Block, span);
        }
        visit::visit_expr_unsafe(self, expression);
    }

    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        if let Some(token) = &function.sig.unsafety {
            if let Some(span) = span_u32(token) {
                self.push_finding(UnsafeKind::Function, span);
            }
        }
        visit::visit_item_fn(self, function);
    }

    fn visit_impl_item_fn(&mut self, method: &'ast syn::ImplItemFn) {
        if let Some(token) = &method.sig.unsafety {
            if let Some(span) = span_u32(token) {
                self.push_finding(UnsafeKind::Function, span);
            }
        }
        visit::visit_impl_item_fn(self, method);
    }

    fn visit_trait_item_fn(&mut self, method: &'ast syn::TraitItemFn) {
        if let Some(token) = &method.sig.unsafety {
            if let Some(span) = span_u32(token) {
                self.push_finding(UnsafeKind::Function, span);
            }
        }
        visit::visit_trait_item_fn(self, method);
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        if let Some(token) = &item.unsafety {
            if let Some(span) = span_u32(token) {
                self.push_finding(UnsafeKind::Trait, span);
            }
        }
        visit::visit_item_trait(self, item);
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        // Output-9 step 5: the built-in `derive(Clone)` of a `Copy` type emits the compiler's own
        // marker impl `unsafe impl ::core::clone::TrivialClone`. It is no `unsafe` code that a
        // workspace or a dependency wrote, so a macro output with it is not a finding.
        if self.source.call_site.is_some() && is_trivial_clone_marker(item) {
            visit::visit_item_impl(self, item);
            return;
        }
        if let Some(token) = &item.unsafety {
            if let Some(span) = span_u32(token) {
                self.push_finding(UnsafeKind::Impl, span);
            }
        }
        visit::visit_item_impl(self, item);
    }
}

/// `unsafe impl ::core::clone::TrivialClone for …` (also written as `core::clone::TrivialClone`):
/// the marker impl of the built-in `Clone` derive.
fn is_trivial_clone_marker(item: &syn::ItemImpl) -> bool {
    let Some((_, path, _)) = &item.trait_ else {
        return false;
    };
    let segments = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>();
    segments == ["core", "clone", "TrivialClone"]
}

/// Whether the `unsafe` at `unsafe_offset` has a `SAFETY` comment (on-point slice 5, defect
/// `06 I-5`): a comment on its own line, or the comment block directly above that line. The block
/// is every comment line (`//`, `///`, `/* … */` and its `*` lines) up to the first line that is
/// code or blank; single-line attributes (`#[…]`) inside the block are skipped. A comment above a
/// line of code belongs to that line, not to an `unsafe` below it.
pub(crate) fn has_safety_comment_in_preceding_lines(text: &str, unsafe_offset: usize) -> bool {
    if unsafe_offset > text.len() || !text.is_char_boundary(unsafe_offset) {
        return false;
    }
    let prefix = &text[..unsafe_offset];
    let line_start = prefix.rfind('\n').map(|position| position + 1).unwrap_or(0);
    let line_end = text[unsafe_offset..]
        .find('\n')
        .map_or(text.len(), |position| unsafe_offset + position);
    if comment_of_line(&text[line_start..line_end])
        .is_some_and(|comment| comment.contains("SAFETY"))
    {
        return true;
    }
    let preceding = &prefix[..line_start];
    let mut lines = preceding.split('\n').collect::<Vec<_>>();
    if lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    for line in lines.iter().rev() {
        let trimmed = line.trim();
        if trimmed.starts_with("#[") && trimmed.ends_with(']') {
            continue;
        }
        if !is_comment_line(trimmed) {
            return false;
        }
        if trimmed.contains("SAFETY") {
            return true;
        }
    }
    false
}

/// A line of a comment: `//…`, `/*…`, a `*` line of a block, or a line that ends a block.
fn is_comment_line(trimmed: &str) -> bool {
    trimmed.starts_with("//")
        || trimmed.starts_with("/*")
        || trimmed.starts_with('*')
        || (trimmed.ends_with("*/") && !trimmed.is_empty())
}

/// The comment part of one line of code: from its `//`, or from its `/*`.
fn comment_of_line(line: &str) -> Option<&str> {
    let line_comment = line.find("//");
    let block_comment = line.find("/*");
    match (line_comment, block_comment) {
        (Some(a), Some(b)) => Some(&line[a.min(b)..]),
        (Some(at), None) | (None, Some(at)) => Some(&line[at..]),
        (None, None) => None,
    }
}

#[cfg(test)]
#[path = "../tests/unsafe_blocks_tests.rs"]
mod tests;
