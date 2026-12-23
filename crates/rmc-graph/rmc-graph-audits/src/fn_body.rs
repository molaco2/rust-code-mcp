use std::collections::{BTreeSet, HashSet};

use anyhow::Result;
use rmc_graph_model::{NodeId, SemanticCapability};
use rmc_graph_query::model::{AuditUncertainty, FnBodyAuditFinding, FnBodyAuditOutput};
use rmc_graph_store::OpenedSnapshot;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

use crate::syntax::{
    AuditContext, AuditLoadOptions, AuditSource, CALL_AUDIT_CAPABILITIES,
    SOURCE_AUDIT_CAPABILITIES, WorkerAuditView, default_audit_workers,
    parallel_map_ordered_with_workers, parse_audit_file_if_relevant, span_u32,
};

/// Co-located sort order label for [`run`] (`15 I-13`).
pub const ORDER_BY: &str = "file_then_span";

/// Canonical target paths matched by the `transmute` pattern.
pub(crate) const KNOWN_TRANSMUTE_PATHS: &[&str] = &["std::mem::transmute", "core::mem::transmute"];

pub const ALL_PATTERNS: &[&str] = &[
    "unwrap",
    "expect",
    "panic_macros",
    "unwrap_unchecked",
    "transmute",
    "await_in_guard_scope",
    "self_recursion",
    "unbounded_loop",
];

pub(crate) fn parse_pattern_filter(
    input: Option<&[String]>,
) -> Result<HashSet<&'static str>, String> {
    match input {
        None | Some([]) => Ok(ALL_PATTERNS.iter().copied().collect()),
        Some(items) => items
            .iter()
            .map(|name| {
                ALL_PATTERNS
                    .iter()
                    .copied()
                    .find(|valid| *valid == name)
                    .ok_or_else(|| format!("unknown pattern `{name}`; valid: {ALL_PATTERNS:?}"))
            })
            .collect(),
    }
}

fn requested_capabilities(patterns: &HashSet<&str>) -> &'static [SemanticCapability] {
    if patterns.contains("self_recursion") || patterns.contains("transmute") {
        CALL_AUDIT_CAPABILITIES
    } else {
        // Method spellings, macros, loops and lexical guard scopes are source patterns,
        // not assertions about inferred types, expanded calls, or actual drop scopes.
        SOURCE_AUDIT_CAPABILITIES
    }
}

/// Sound syntactic pre-filter for [`FunctionVisitor`].
///
/// Guardrail: `self_recursion` has no fixed ASCII keyword (any function `f` may call `f`), so
/// whenever `self_recursion` is enabled this always returns `true`. When `self_recursion` is not
/// enabled, every remaining pattern has an exact necessary ASCII substring (plus
/// `has_resolved_transmute` for cross-file re-exported `transmute` aliases).
pub(crate) fn source_may_match_patterns(
    text: &str,
    patterns: &HashSet<&str>,
    has_resolved_transmute: bool,
) -> bool {
    if patterns.contains("self_recursion") {
        return true;
    }
    patterns.iter().any(|pattern| match *pattern {
        "unwrap" => text.contains("unwrap"),
        "expect" => text.contains("expect"),
        "unwrap_unchecked" => {
            text.contains("unwrap_unchecked") || text.contains("unwrap_err_unchecked")
        }
        "panic_macros" => {
            text.contains("panic")
                || text.contains("unreachable")
                || text.contains("todo")
                || text.contains("unimplemented")
        }
        "transmute" => has_resolved_transmute || text.contains("transmute"),
        "await_in_guard_scope" => {
            text.contains("await")
                && GUARD_TEXT_NEEDLES
                    .iter()
                    .any(|needle| text.contains(needle))
        }
        "unbounded_loop" => text.contains("loop"),
        _ => true,
    })
}

pub(crate) fn run(
    snap: &OpenedSnapshot,
    crate_filter: Option<NodeId>,
    admitted: Option<&BTreeSet<NodeId>>,
    patterns: HashSet<&'static str>,
    skip_test_fns: bool,
) -> Result<FnBodyAuditOutput> {
    run_with_workers(
        snap,
        crate_filter,
        admitted,
        patterns,
        skip_test_fns,
        default_audit_workers(),
    )
}

pub(crate) fn run_with_workers(
    snap: &OpenedSnapshot,
    crate_filter: Option<NodeId>,
    admitted: Option<&BTreeSet<NodeId>>,
    patterns: HashSet<&'static str>,
    skip_test_fns: bool,
    max_workers: usize,
) -> Result<FnBodyAuditOutput> {
    let mut context = AuditContext::load_admitted_with(
        snap,
        crate_filter,
        admitted,
        requested_capabilities(&patterns),
        AuditLoadOptions::SYNTAX_SCAN,
    )?;
    run_on_context_with_workers(&mut context, patterns, skip_test_fns, max_workers)
}

pub(crate) fn run_on_context_with_workers(
    context: &mut AuditContext<'_>,
    patterns: HashSet<&'static str>,
    skip_test_fns: bool,
    max_workers: usize,
) -> Result<FnBodyAuditOutput> {
    let resolved_transmute_files =
        if patterns.contains("transmute") && !patterns.contains("self_recursion") {
            context.files_calling_known_targets(KNOWN_TRANSMUTE_PATHS)?
        } else {
            HashSet::new()
        };
    let per_file = parallel_map_ordered_with_workers(
        &context.sources,
        max_workers,
        || context.worker_view(),
        |worker, source| {
            let mut dynamic = Vec::new();
            let may_match = source_may_match_patterns(
                &source.text,
                &patterns,
                resolved_transmute_files.contains(&source.path),
            );
            let Some(file) =
                parse_audit_file_if_relevant(source, skip_test_fns, may_match, &mut dynamic)
            else {
                return Ok((Vec::new(), dynamic));
            };
            let mut visitor = FunctionVisitor {
                worker,
                source,
                patterns: &patterns,
                skip_test_fns,
                findings: Vec::new(),
                uncertainties: Vec::new(),
            };
            visitor.visit_file(&file);
            let file_findings = visitor.findings;
            dynamic.extend(visitor.uncertainties);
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
    findings.sort_by(|left, right| {
        left.file
            .cmp(&right.file)
            .then_with(|| left.span.cmp(&right.span))
            .then_with(|| left.pattern.cmp(&right.pattern))
    });
    let mut patterns_used = patterns.into_iter().map(str::to_string).collect::<Vec<_>>();
    patterns_used.sort();
    Ok(FnBodyAuditOutput {
        patterns_used,
        findings,
        uncertainties: std::mem::take(&mut context.uncertainties),
    })
}

struct FunctionVisitor<'a, 'ctx> {
    worker: &'a mut WorkerAuditView<'ctx>,
    source: &'a AuditSource,
    patterns: &'a HashSet<&'static str>,
    skip_test_fns: bool,
    findings: Vec<FnBodyAuditFinding>,
    uncertainties: Vec<AuditUncertainty>,
}

impl FunctionVisitor<'_, '_> {
    fn scan(&mut self, block: &syn::Block) -> bool {
        let Some(block_span) = span_u32(block) else {
            return true;
        };
        let (target, qualified_name) =
            self.worker
                .enclosing_function(&self.source.path, block_span.0, block_span.1);
        if self.skip_test_fns && self.worker.enclosed_by_cfg_test(target) {
            return false;
        }
        let display_name = qualified_name
            .as_deref()
            .and_then(|name| name.rsplit("::").next());
        let mut body = BodyVisitor {
            worker: self.worker,
            source: self.source,
            patterns: self.patterns,
            target,
            qualified_name: qualified_name.as_deref(),
            display_name,
            guard_stack: Vec::new(),
            raw: Vec::new(),
            uncertainties: Vec::new(),
        };
        body.visit_block(block);
        self.findings
            .extend(body.raw.into_iter().map(|raw| FnBodyAuditFinding {
                target: target.map(|id| id.to_hex()),
                qualified_name: qualified_name.clone(),
                pattern: raw.pattern.to_string(),
                file: self.source.path.clone(),
                span: raw.span,
                context: build_context(&self.source.text, raw.span.0 as usize, raw.span.1 as usize),
            }));
        self.uncertainties.extend(body.uncertainties);
        true
    }
}

impl<'ast> Visit<'ast> for FunctionVisitor<'_, '_> {
    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        if self.scan(&function.block) {
            visit::visit_item_fn(self, function);
        }
    }

    fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
        if self.scan(&function.block) {
            visit::visit_impl_item_fn(self, function);
        }
    }

    fn visit_trait_item_fn(&mut self, function: &'ast syn::TraitItemFn) {
        if function
            .default
            .as_ref()
            .is_none_or(|block| self.scan(block))
        {
            visit::visit_trait_item_fn(self, function);
        }
    }
}

#[derive(Clone, Copy)]
struct RawFinding {
    pattern: &'static str,
    span: (u32, u32),
}

struct BodyVisitor<'a, 'ctx> {
    worker: &'a mut WorkerAuditView<'ctx>,
    source: &'a AuditSource,
    patterns: &'a HashSet<&'static str>,
    target: Option<NodeId>,
    qualified_name: Option<&'a str>,
    display_name: Option<&'a str>,
    guard_stack: Vec<bool>,
    raw: Vec<RawFinding>,
    uncertainties: Vec<AuditUncertainty>,
}

impl BodyVisitor<'_, '_> {
    fn push(&mut self, pattern: &'static str, value: &impl syn::spanned::Spanned) {
        if self.patterns.contains(pattern) {
            if let Some(span) = span_u32(value) {
                self.raw.push(RawFinding { pattern, span });
            }
        }
    }

    fn resolved_call(&mut self, callee: &impl syn::spanned::Spanned) -> Option<String> {
        let range = callee.span().byte_range();
        self.worker.resolved_call_target(
            &self.source.path,
            u32::try_from(range.start).ok()?,
            u32::try_from(range.end).ok()?,
            self.target,
        )
    }

    /// Prefer resolved self identity; fail open on unresolved self-spelled or
    /// alias/cast forms so M-007 never reports a clean empty for the residual.
    fn classify_self_recursion(
        &mut self,
        callee: &impl syn::spanned::Spanned,
        site: &impl syn::spanned::Spanned,
        leaf: Option<&str>,
    ) {
        match self.resolved_call(callee).as_deref() {
            Some(qualified_name) if Some(qualified_name) == self.qualified_name => {
                self.push("self_recursion", site);
            }
            None if leaf == self.display_name => {
                self.unresolved_call(site, "unresolved_self_recursion_candidate");
            }
            None if self.callee_spells_self_name(callee) => {
                self.unresolved_call(site, "unresolved_self_recursion_alias_candidate");
            }
            _ => {}
        }
    }

    fn callee_spells_self_name(&self, callee: &impl syn::spanned::Spanned) -> bool {
        let Some(name) = self.display_name else {
            return false;
        };
        let range = callee.span().byte_range();
        let text = self.source.text.get(range).unwrap_or("");
        text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .any(|token| token == name)
    }

    fn unresolved_call(&mut self, value: &impl syn::spanned::Spanned, reason: &str) {
        self.uncertainties.push(AuditUncertainty {
            file: Some(self.source.path.clone()),
            span: span_u32(value),
            capability: "calls".to_string(),
            reason: reason.to_string(),
            gap_ids: Vec::new(),
        });
    }
}

impl<'ast> Visit<'ast> for BodyVisitor<'_, '_> {
    fn visit_item_fn(&mut self, _function: &'ast syn::ItemFn) {}
    fn visit_impl_item_fn(&mut self, _function: &'ast syn::ImplItemFn) {}
    fn visit_trait_item_fn(&mut self, _function: &'ast syn::TraitItemFn) {}

    fn visit_block(&mut self, block: &'ast syn::Block) {
        let track_guards = self.patterns.contains("await_in_guard_scope");
        let inherited = self.guard_stack.last().copied().unwrap_or(false);
        let mut preceding_guard = false;
        for statement in &block.stmts {
            if track_guards {
                self.guard_stack.push(inherited || preceding_guard);
            }
            self.visit_stmt(statement);
            if track_guards {
                self.guard_stack.pop();
                if let syn::Stmt::Local(local) = statement {
                    let range = local.span().byte_range();
                    let text = self.source.text.get(range).unwrap_or("");
                    if GUARD_TEXT_NEEDLES
                        .iter()
                        .any(|needle| text.contains(needle))
                    {
                        preceding_guard = true;
                    }
                }
            }
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "unwrap" {
            self.push("unwrap", call);
        } else if call.method == "expect" {
            self.push("expect", call);
        } else if call.method == "unwrap_unchecked" || call.method == "unwrap_err_unchecked" {
            self.push("unwrap_unchecked", call);
        }
        if self.patterns.contains("self_recursion") {
            let name = call.method.to_string();
            self.classify_self_recursion(&call.method, call, Some(name.as_str()));
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        let check_transmute = self.patterns.contains("transmute");
        let check_self_recursion = self.patterns.contains("self_recursion");
        if check_transmute || check_self_recursion {
            let leaf = match &*call.func {
                syn::Expr::Path(path) => path
                    .path
                    .segments
                    .last()
                    .map(|segment| segment.ident.to_string()),
                _ => None,
            };
            if check_transmute {
                match self.resolved_call(&*call.func).as_deref() {
                    Some("std::mem::transmute" | "core::mem::transmute") => {
                        self.push("transmute", call);
                        self.unresolved_call(call, "resolved_transmute_identity_unverified");
                    }
                    Some(_) => {}
                    None if leaf.as_deref() == Some("transmute") => {
                        let explicit = match &*call.func {
                            syn::Expr::Path(path) => path
                                .path
                                .segments
                                .iter()
                                .map(|segment| segment.ident.to_string())
                                .collect::<Vec<_>>()
                                .join("::"),
                            _ => String::new(),
                        };
                        if matches!(
                            explicit.as_str(),
                            "std::mem::transmute" | "core::mem::transmute"
                        ) {
                            self.push("transmute", call);
                            self.unresolved_call(call, "source_spelling_transmute_fallback");
                        } else {
                            self.unresolved_call(call, "unresolved_transmute_candidate");
                        }
                    }
                    _ => {}
                }
            }
            if check_self_recursion {
                self.classify_self_recursion(&*call.func, call, leaf.as_deref());
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_macro(&mut self, value: &'ast syn::Macro) {
        if self.patterns.contains("panic_macros") {
            let name = value
                .path
                .segments
                .last()
                .map(|segment| segment.ident.to_string());
            if name.as_deref().is_some_and(|name| {
                matches!(name, "panic" | "unreachable" | "todo" | "unimplemented")
            }) {
                self.push("panic_macros", value);
            }
        }
        visit::visit_macro(self, value);
    }

    fn visit_expr_await(&mut self, value: &'ast syn::ExprAwait) {
        if self.patterns.contains("await_in_guard_scope")
            && self.guard_stack.last().copied().unwrap_or(false)
        {
            self.push("await_in_guard_scope", value);
            self.uncertainties.push(AuditUncertainty {
                file: Some(self.source.path.clone()),
                span: span_u32(value),
                capability: "types".into(),
                reason: "source_spelling_guard_scope_fallback".into(),
                gap_ids: Vec::new(),
            });
        }
        visit::visit_expr_await(self, value);
    }

    fn visit_expr_loop(&mut self, value: &'ast syn::ExprLoop) {
        if self.patterns.contains("unbounded_loop") {
            let mut exits = ExitVisitor(false);
            exits.visit_block(&value.body);
            if !exits.0 {
                self.push("unbounded_loop", value);
            }
        }
        visit::visit_expr_loop(self, value);
    }
}

struct ExitVisitor(bool);

impl<'ast> Visit<'ast> for ExitVisitor {
    fn visit_expr_break(&mut self, _value: &'ast syn::ExprBreak) {
        self.0 = true;
    }
    fn visit_expr_return(&mut self, _value: &'ast syn::ExprReturn) {
        self.0 = true;
    }
    fn visit_expr_try(&mut self, _value: &'ast syn::ExprTry) {
        self.0 = true;
    }
}

const GUARD_TEXT_NEEDLES: &[&str] = &[
    "MutexGuard",
    "RwLockReadGuard",
    "RwLockWriteGuard",
    "Guard",
    "Ref<",
    "RefMut<",
    ".lock()",
    ".read()",
    ".write()",
];

fn build_context(text: &str, start: usize, end: usize) -> String {
    if start >= text.len() {
        return String::new();
    }
    let end = end.min(text.len());
    let line_start = text[..start]
        .rfind('\n')
        .map(|position| position + 1)
        .unwrap_or(0);
    let line_end = text[end..]
        .find('\n')
        .map(|position| end + position)
        .unwrap_or(text.len());
    let previous = if line_start == 0 {
        0
    } else {
        text[..line_start - 1]
            .rfind('\n')
            .map(|position| position + 1)
            .unwrap_or(0)
    };
    let next = if line_end == text.len() {
        line_end
    } else {
        text[line_end + 1..]
            .find('\n')
            .map(|position| line_end + 1 + position)
            .unwrap_or(text.len())
    };
    text[previous..next].trim().to_string()
}

#[cfg(test)]
#[path = "../tests/fn_body_tests.rs"]
mod tests;
