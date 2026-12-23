use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use rmc_graph_model::NodeId;
use rmc_graph_query::model::{
    AuditUncertainty, ChannelCapacityAuditOutput, ChannelCapacityFinding,
};
use rmc_graph_store::OpenedSnapshot;
use syn::visit::{self, Visit};

use crate::syntax::{
    AuditContext, AuditLoadOptions, AuditSource, CALL_AUDIT_CAPABILITIES, WorkerAuditView,
    default_audit_workers, macro_argument_expressions, parallel_map_ordered_with_workers,
    parse_audit_file_if_relevant, span_u32,
};

/// Co-located sort order label for [`run`] (`15 I-13`).
pub const ORDER_BY: &str = "file_then_span";

/// Exhaustive set of canonical paths recognized by [`classify_channel_path`].
pub(crate) const KNOWN_CHANNEL_PATHS: &[&str] = &[
    "tokio::sync::mpsc::channel",
    "tokio::sync::mpsc::bounded::channel",
    "tokio::sync::mpsc::unbounded_channel",
    "tokio::sync::mpsc::unbounded::unbounded_channel",
    "tokio::sync::oneshot::channel",
    "tokio::sync::broadcast::channel",
    "tokio::sync::watch::channel",
    "std::sync::mpsc::channel",
    "std::sync::mpsc::sync_channel",
    "crossbeam_channel::bounded",
    "crossbeam_channel::unbounded",
    "flume::bounded",
    "flume::unbounded",
];

/// Sound syntactic pre-filter for [`ChannelVisitor`]: every path in [`KNOWN_CHANNEL_PATHS`] and
/// every leaf in [`is_channel_constructor_name`] ends with one of `channel`, `sync_channel`,
/// `unbounded_channel`, `bounded`, or `unbounded` — all of which contain either `"channel"` or
/// `"bounded"` (including `use flume::unbounded as mk;` in the same file). Cross-file re-export
/// aliases that resolve to a target in [`KNOWN_CHANNEL_PATHS`] are covered separately by
/// [`AuditContext::files_calling_known_targets`].
pub(crate) fn source_may_contain_channel(text: &str) -> bool {
    text.contains("channel") || text.contains("bounded")
}

pub(crate) fn run(
    snap: &OpenedSnapshot,
    crate_filter: Option<NodeId>,
    admitted: Option<&BTreeSet<NodeId>>,
    skip_test_fns: bool,
) -> Result<ChannelCapacityAuditOutput> {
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
    crate_filter: Option<NodeId>,
    admitted: Option<&BTreeSet<NodeId>>,
    skip_test_fns: bool,
    max_workers: usize,
) -> Result<ChannelCapacityAuditOutput> {
    // Channel names remain qualified-name/source heuristics; Types cannot certify library identity.
    let mut context = AuditContext::load_admitted_with(
        snap,
        crate_filter,
        admitted,
        CALL_AUDIT_CAPABILITIES,
        AuditLoadOptions::SYNTAX_SCAN,
    )?;
    run_on_context_with_workers(&mut context, skip_test_fns, max_workers)
}

pub(crate) fn run_on_context_with_workers(
    context: &mut AuditContext<'_>,
    skip_test_fns: bool,
    max_workers: usize,
) -> Result<ChannelCapacityAuditOutput> {
    let resolved_target_files = context.files_calling_known_targets(KNOWN_CHANNEL_PATHS)?;
    let per_file = parallel_map_ordered_with_workers(
        &context.sources,
        max_workers,
        || context.worker_view(),
        |worker, source| {
            let mut dynamic = Vec::new();
            let may_match = resolved_target_files.contains(&source.path)
                || source_may_contain_channel(&source.text);
            let Some(file) =
                parse_audit_file_if_relevant(source, skip_test_fns, may_match, &mut dynamic)
            else {
                return Ok((Vec::new(), dynamic));
            };
            let mut visitor = ChannelVisitor {
                worker,
                source,
                skip_test_fns,
                findings: Vec::new(),
                uncertainties: Vec::new(),
                scopes: vec![UseScope::of_items(&file.items, false)],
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
    });
    Ok(ChannelCapacityAuditOutput {
        findings,
        uncertainties: std::mem::take(&mut context.uncertainties),
    })
}

struct ChannelVisitor<'a, 'ctx> {
    worker: &'a mut WorkerAuditView<'ctx>,
    source: &'a AuditSource,
    skip_test_fns: bool,
    findings: Vec<ChannelCapacityFinding>,
    uncertainties: Vec<AuditUncertainty>,
    /// The `use` imports in scope, innermost last (on-point slice 5, defect `06 I-1`).
    scopes: Vec<UseScope>,
}

/// The `use` imports of one scope: a file or a module (which sees no outer import, except
/// through `use super::*`), or a block (which sees the imports around it).
#[derive(Debug, Default)]
pub(crate) struct UseScope {
    /// The local name of each import and the path that it names.
    names: HashMap<String, Vec<String>>,
    /// The paths of glob imports (`use a::b::*`).
    globs: Vec<Vec<String>>,
    /// Whether the scope sees the imports of the scope around it.
    inherits: bool,
}

impl UseScope {
    pub(crate) fn of_items(items: &[syn::Item], inherits: bool) -> Self {
        let mut scope = Self {
            inherits,
            ..Self::default()
        };
        for item in items {
            if let syn::Item::Use(item) = item {
                scope.collect(&mut Vec::new(), &item.tree);
            }
        }
        scope
    }

    fn of_block(block: &syn::Block) -> Self {
        let mut scope = Self {
            inherits: true,
            ..Self::default()
        };
        for statement in &block.stmts {
            if let syn::Stmt::Item(syn::Item::Use(item)) = statement {
                scope.collect(&mut Vec::new(), &item.tree);
            }
        }
        scope
    }

    fn collect(&mut self, prefix: &mut Vec<String>, tree: &syn::UseTree) {
        match tree {
            syn::UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.collect(prefix, &path.tree);
                prefix.pop();
            }
            syn::UseTree::Name(name) => {
                let name = name.ident.to_string();
                if name == "self" {
                    if let Some(last) = prefix.last() {
                        self.names.insert(last.clone(), prefix.clone());
                    }
                } else {
                    let mut full = prefix.clone();
                    full.push(name.clone());
                    self.names.insert(name, full);
                }
            }
            syn::UseTree::Rename(rename) => {
                let mut full = prefix.clone();
                if rename.ident != "self" {
                    full.push(rename.ident.to_string());
                }
                self.names.insert(rename.rename.to_string(), full);
            }
            syn::UseTree::Glob(_) => {
                if prefix.as_slice() == ["super"] {
                    // `use super::*` brings the parent module's imports into a child module.
                    self.inherits = true;
                } else {
                    self.globs.push(prefix.clone());
                }
            }
            syn::UseTree::Group(group) => {
                for tree in &group.items {
                    self.collect(prefix, tree);
                }
            }
        }
    }
}

/// The full paths that the written path `segments` can name under the imports of `scopes`
/// (innermost last): the import of its first segment, else each glob import of the nearest scope
/// that has one, then the path as written.
pub(crate) fn expanded_paths(scopes: &[UseScope], segments: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(first) = segments.first() {
        let mut globs = Vec::new();
        for scope in scopes.iter().rev() {
            if let Some(full) = scope.names.get(first) {
                let mut path = full.clone();
                path.extend(segments[1..].iter().cloned());
                out.push(path.join("::"));
                break;
            }
            if globs.is_empty() {
                globs = scope
                    .globs
                    .iter()
                    .map(|glob| {
                        let mut path = glob.clone();
                        path.extend(segments.iter().cloned());
                        path.join("::")
                    })
                    .collect();
            }
            if !scope.inherits {
                break;
            }
        }
        if out.is_empty() {
            out.extend(globs);
        }
    }
    out.push(segments.join("::"));
    out
}

impl ChannelVisitor<'_, '_> {
    /// The channel kind of a written callee path, read through the imports in scope.
    fn classify_written(&self, function: &syn::Expr) -> Option<ChannelClass> {
        let syn::Expr::Path(path) = function else {
            return None;
        };
        let segments = path
            .path
            .segments
            .iter()
            .map(|segment| segment.ident.to_string())
            .collect::<Vec<_>>();
        if path.path.leading_colon.is_some() {
            return classify_channel_path(&segments.join("::"));
        }
        expanded_paths(&self.scopes, &segments)
            .iter()
            .find_map(|full| classify_channel_path(full))
    }
}

impl<'ast> Visit<'ast> for ChannelVisitor<'_, '_> {
    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        let Some((_, items)) = &module.content else {
            return;
        };
        self.scopes.push(UseScope::of_items(items, false));
        visit::visit_item_mod(self, module);
        self.scopes.pop();
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.scopes.push(UseScope::of_block(block));
        visit::visit_block(self, block);
        self.scopes.pop();
    }

    /// On-point slice 5 (root cause 6.6): a channel made inside a macro argument
    /// (`assert!(.., mpsc::channel(1) ..)`, `vec![..]`) is read as an expression list.
    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        for expression in macro_argument_expressions(mac) {
            self.visit_expr(&expression);
        }
        visit::visit_macro(self, mac);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        let Some(call_span) = span_u32(call) else {
            visit::visit_expr_call(self, call);
            return;
        };
        let Some(callee_span) = span_u32(&*call.func) else {
            visit::visit_expr_call(self, call);
            return;
        };
        let (enclosing, enclosing_name) =
            self.worker
                .enclosing_function(&self.source.path, call_span.0, call_span.1);
        if self.skip_test_fns && self.worker.enclosed_by_cfg_test(enclosing) {
            visit::visit_expr_call(self, call);
            return;
        }
        let target = self.worker.resolved_call_target(
            &self.source.path,
            callee_span.0,
            callee_span.1,
            enclosing,
        );
        // On-point slice 5 (defect `06 I-1`): the written path is read through the `use` imports
        // in scope, so `mpsc::channel(8)` after `use tokio::sync::mpsc;` is a tokio channel.
        let (classification, identity_unverified) = match target.as_deref() {
            Some(qualified_name) => (classify_channel_path(qualified_name), true),
            None => (self.classify_written(&call.func), true),
        };
        if let Some(ChannelClass {
            kind,
            bounded,
            capacity,
        }) = classification
        {
            let capacity = match capacity {
                ChannelCapacity::FirstArgument => call.args.first().and_then(literal_capacity),
                ChannelCapacity::Fixed(capacity) => Some(capacity),
                ChannelCapacity::None => None,
            };
            self.findings.push(ChannelCapacityFinding {
                crate_name: self.source.crate_name.clone(),
                kind: kind.to_string(),
                bounded,
                capacity,
                file: self.source.path.clone(),
                span: call_span,
                enclosing_function: enclosing.map(|id| id.to_hex()),
                enclosing_function_name: enclosing_name,
            });
            if identity_unverified {
                self.uncertainties.push(AuditUncertainty {
                    file: Some(self.source.path.clone()),
                    span: Some(call_span),
                    capability: "calls".to_string(),
                    reason: if target.is_some() {
                        "resolved_channel_identity_unverified".to_string()
                    } else {
                        "source_spelling_channel_fallback".to_string()
                    },
                    gap_ids: Vec::new(),
                });
            }
        } else if target.is_none()
            && path_leaf(&call.func)
                .as_deref()
                .is_some_and(is_channel_constructor_name)
        {
            self.uncertainties.push(AuditUncertainty {
                file: Some(self.source.path.clone()),
                span: Some(call_span),
                capability: "calls".to_string(),
                reason: "unresolved_channel_constructor".to_string(),
                gap_ids: Vec::new(),
            });
        }
        visit::visit_expr_call(self, call);
    }
}

/// Where the capacity of a channel comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChannelCapacity {
    /// The first argument, when it is an integer literal.
    FirstArgument,
    /// A fixed capacity: a oneshot or a watch channel holds one value.
    Fixed(u64),
    /// Unbounded.
    None,
}

/// The kind of one channel constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChannelClass {
    pub(crate) kind: &'static str,
    pub(crate) bounded: bool,
    pub(crate) capacity: ChannelCapacity,
}

/// The channel constructors that the audit knows, by full path (on-point slice 5 added the
/// tokio `oneshot`, `broadcast`, and `watch` channels).
pub(crate) fn classify_channel_path(path: &str) -> Option<ChannelClass> {
    let class = |kind, bounded, capacity| {
        Some(ChannelClass {
            kind,
            bounded,
            capacity,
        })
    };
    match path {
        "tokio::sync::mpsc::channel" | "tokio::sync::mpsc::bounded::channel" => {
            class("tokio_mpsc", true, ChannelCapacity::FirstArgument)
        }
        "tokio::sync::mpsc::unbounded_channel"
        | "tokio::sync::mpsc::unbounded::unbounded_channel" => {
            class("tokio_unbounded", false, ChannelCapacity::None)
        }
        "tokio::sync::oneshot::channel" => class("tokio_oneshot", true, ChannelCapacity::Fixed(1)),
        "tokio::sync::broadcast::channel" => {
            class("tokio_broadcast", true, ChannelCapacity::FirstArgument)
        }
        "tokio::sync::watch::channel" => class("tokio_watch", true, ChannelCapacity::Fixed(1)),
        "std::sync::mpsc::channel" => class("std_mpsc", false, ChannelCapacity::None),
        "std::sync::mpsc::sync_channel" => {
            class("std_sync_channel", true, ChannelCapacity::FirstArgument)
        }
        "crossbeam_channel::bounded" => {
            class("crossbeam_bounded", true, ChannelCapacity::FirstArgument)
        }
        "crossbeam_channel::unbounded" => {
            class("crossbeam_unbounded", false, ChannelCapacity::None)
        }
        "flume::bounded" => class("flume_bounded", true, ChannelCapacity::FirstArgument),
        "flume::unbounded" => class("flume_unbounded", false, ChannelCapacity::None),
        _ => None,
    }
}

fn literal_capacity(expression: &syn::Expr) -> Option<u64> {
    let syn::Expr::Lit(value) = expression else {
        return None;
    };
    let syn::Lit::Int(value) = &value.lit else {
        return None;
    };
    value.base10_parse().ok()
}

fn path_leaf(expression: &syn::Expr) -> Option<String> {
    let syn::Expr::Path(path) = expression else {
        return None;
    };
    path.path
        .segments
        .last()
        .map(|segment| segment.ident.to_string())
}

fn is_channel_constructor_name(name: &str) -> bool {
    matches!(
        name,
        "channel" | "sync_channel" | "bounded" | "unbounded" | "unbounded_channel"
    )
}

#[cfg(test)]
#[path = "../tests/channel_tests.rs"]
mod tests;
