//! Pure audit runners: open a snapshot (or take one), run the audit, render
//! findings into the external DTOs from `rmc_graph_query::model`.
//!
//! Moved here from `rmc-graph`'s `graph/query/audits.rs`. The directory /
//! The crate-filter helper is shared by snapshot and syntax audits.

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;

#[cfg(test)]
use rmc_graph_model::SemanticCapability;
use rmc_graph_model::{NodeId, NodeKind, item_kind_display_label};
use rmc_graph_query::model::{
    AuditUncertainty, ChannelCapacityAuditOutput, DeriveAuditFinding, FnBodyAuditOutput,
    MissingDocsAuditFinding, MutStaticAuditFinding, MutStaticFinding, RecursionCheckOutput,
    RecursionCycle, UnsafeAuditOutput,
};
use rmc_graph_roles::{CodeRole, RoleMap};
use rmc_graph_store::OpenedSnapshot;

use crate::model::{
    ChannelCapacityAuditOptions, DeriveAuditOptions, FnBodyAuditOptions, GraphAuditError,
    MissingDocsAuditOptions, MutStaticAuditOptions, ProvedAuditOutput, RecursionCheckOptions,
    UnsafeAuditOptions,
};
use crate::statics::SnapshotAuditsExt;
use crate::syntax::{
    AuditContext, AuditLoadOptions, CALL_AUDIT_CAPABILITIES, SOURCE_AUDIT_CAPABILITIES,
};
use crate::{channel, derive, docs, fn_body, recursion, unsafe_blocks};

pub fn run_unsafe_audit(
    _directory: &std::path::Path,
    snap: &OpenedSnapshot,
) -> Result<UnsafeAuditOutput> {
    run_unsafe_audit_filtered(snap, None)
}

/// Unsafe audit with optional crate qualified-name filter (RW-16).
pub fn run_unsafe_audit_filtered(
    snap: &OpenedSnapshot,
    crate_name: Option<&str>,
) -> Result<UnsafeAuditOutput> {
    let crate_filter = resolve_crate_filter(snap, crate_name)?;
    unsafe_blocks::run(snap, crate_filter, None, false)
}

/// The unsafe audit over the compilations of `options` (output-9 step 5: the role filter of a
/// request), with the `unsafe` syntax of `#[cfg(test)]` code left out when `skip_test_fns`.
pub fn run_unsafe_audit_with(
    snap: &OpenedSnapshot,
    options: UnsafeAuditOptions,
) -> Result<UnsafeAuditOutput> {
    let crate_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    unsafe_blocks::run(
        snap,
        crate_filter,
        options.compilations.as_ref(),
        options.skip_test_fns,
    )
}

pub fn run_channel_capacity_audit(
    _directory: &std::path::Path,
    snap: &OpenedSnapshot,
    options: ChannelCapacityAuditOptions,
) -> Result<ChannelCapacityAuditOutput> {
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    channel::run(
        snap,
        crate_id_filter,
        options.compilations.as_ref(),
        options.skip_test_fns,
    )
}

pub fn run_fn_body_audit(
    _directory: &std::path::Path,
    snap: &OpenedSnapshot,
    options: FnBodyAuditOptions,
) -> Result<FnBodyAuditOutput> {
    let patterns = fn_body::parse_pattern_filter(options.patterns.as_deref())
        .map_err(GraphAuditError::InvalidPattern)?;
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    fn_body::run(
        snap,
        crate_id_filter,
        options.compilations.as_ref(),
        patterns,
        options.skip_test_fns,
    )
}

/// The granular mut-static audit: it refuses when the workspace has a graph uncertainty.
pub fn run_mut_static_audit(snap: &OpenedSnapshot) -> Result<Vec<MutStaticAuditFinding>> {
    refuse_unproved(
        "mut_static_audit",
        run_mut_static_audit_proved(snap, MutStaticAuditOptions::default())?,
    )
}

/// The mut-static audit over the compilations of `options`, with the findings that no
/// uncertainty can change (see [`ProvedAuditOutput`]). It does not refuse.
pub fn run_mut_static_audit_proved(
    snap: &OpenedSnapshot,
    options: MutStaticAuditOptions,
) -> Result<ProvedAuditOutput<MutStaticAuditFinding>> {
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    let context = AuditContext::load_admitted_with(
        snap,
        crate_id_filter,
        options.compilations.as_ref(),
        SOURCE_AUDIT_CAPABILITIES,
        AuditLoadOptions::UNCERTAINTIES_ONLY,
    )?;
    let mut findings = snap.mut_static_audit_in(Some(context.selected_compilations()))?;
    if options.skip_test_items {
        let roles = RoleMap::for_snapshot(snap)?;
        findings.retain(|finding| {
            !matches!(
                roles.role_of_node(finding.item),
                CodeRole::Test | CodeRole::TestSupport
            )
        });
    }
    Ok(proved_output(
        render_mut_static_findings(findings),
        context.uncertainties,
        |finding| (finding.file.as_deref(), finding.span),
    ))
}

pub fn run_recursion_check(
    snap: &OpenedSnapshot,
    options: RecursionCheckOptions,
) -> Result<RecursionCheckOutput> {
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    let max_cycle_length = recursion::clamp_cycle_length(options.max_cycle_length);
    let narrowed = crate_id_filter.is_some() || options.compilations.is_some();
    let load_options = if narrowed {
        AuditLoadOptions::RECURSION_UNCERTAINTIES
    } else {
        AuditLoadOptions::UNCERTAINTIES_ONLY
    };
    let mut context = AuditContext::load_admitted_with(
        snap,
        crate_id_filter,
        options.compilations.as_ref(),
        CALL_AUDIT_CAPABILITIES,
        load_options,
    )?;
    let cycles = if narrowed {
        recursion::recursion_check_with_scoped_callables(
            snap,
            context.take_selected_callables(),
            max_cycle_length,
        )?
    } else {
        recursion::recursion_check(
            snap,
            recursion::RecursionOpts {
                crate_id_filter,
                admitted: options.compilations,
                max_cycle_length,
            },
        )?
    };
    let mut rendered = Vec::with_capacity(cycles.len());
    if !cycles.is_empty() {
        let rtxn = snap.read_txn()?;
        for cycle in cycles {
            let fns = recursion::enclosing_fn_qualified_names_in_txn(&rtxn, &cycle.fns)?;
            let starting_node_id = cycle.fns.first().map(|id| id.to_hex()).unwrap_or_default();
            rendered.push(RecursionCycle {
                fns,
                cycle_length: cycle.cycle_length,
                direct_recursion: cycle.direct_recursion,
                starting_node_id,
            });
        }
    }
    Ok(RecursionCheckOutput {
        max_cycle_length,
        cycles: rendered,
        uncertainties: context.uncertainties,
    })
}

/// The granular missing-docs audit: it refuses when its scope has a graph uncertainty.
pub fn run_missing_docs_audit(
    snap: &OpenedSnapshot,
    options: MissingDocsAuditOptions,
) -> Result<Vec<MissingDocsAuditFinding>> {
    refuse_unproved(
        "missing_docs_audit",
        run_missing_docs_audit_proved(snap, options)?,
    )
}

/// The missing-docs audit, with the findings that no uncertainty can change (see
/// [`ProvedAuditOutput`]). It does not refuse.
pub fn run_missing_docs_audit_proved(
    snap: &OpenedSnapshot,
    options: MissingDocsAuditOptions,
) -> Result<ProvedAuditOutput<MissingDocsAuditFinding>> {
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    let context = AuditContext::load_admitted_with(
        snap,
        crate_id_filter,
        options.compilations.as_ref(),
        SOURCE_AUDIT_CAPABILITIES,
        AuditLoadOptions::ITEM_AUDIT_UNCERTAINTIES,
    )?;
    let kind_filter = options
        .kind_filter
        .unwrap_or_else(docs::default_kind_filter);
    let findings = docs::missing_docs_audit(
        snap,
        docs::DocsAuditOpts {
            crate_id_filter,
            kind_filter,
            skip_test_items: options.skip_test_items,
            admitted: options.compilations,
        },
    )?;
    // On-point slice 5: a macro output made only of trait impls declares no item that needs
    // docs (a trait-impl member takes the trait's visibility), so it cannot hide a finding.
    let uncertainties = context.uncertainties_without_trait_impl_outputs();
    Ok(proved_output(
        render_missing_docs_findings(findings),
        uncertainties,
        |finding| (finding.file.as_deref(), finding.span),
    ))
}

/// The granular derive audit: it refuses when its scope has a graph uncertainty.
pub fn run_derive_audit(
    snap: &OpenedSnapshot,
    options: DeriveAuditOptions,
) -> Result<Vec<DeriveAuditFinding>> {
    refuse_unproved("derive_audit", run_derive_audit_proved(snap, options)?)
}

/// The derive audit, with the findings that no uncertainty can change (see
/// [`ProvedAuditOutput`]). It does not refuse.
pub fn run_derive_audit_proved(
    snap: &OpenedSnapshot,
    options: DeriveAuditOptions,
) -> Result<ProvedAuditOutput<DeriveAuditFinding>> {
    let crate_id_filter = resolve_crate_filter(snap, options.crate_name.as_deref())?;
    let context = AuditContext::load_admitted_with(
        snap,
        crate_id_filter,
        options.compilations.as_ref(),
        SOURCE_AUDIT_CAPABILITIES,
        AuditLoadOptions::ITEM_AUDIT_UNCERTAINTIES,
    )?;
    let kind_filter = options
        .kind_filter
        .unwrap_or_else(derive::default_kind_filter);
    let findings = derive::derive_audit(
        snap,
        derive::DeriveAuditOpts {
            crate_id_filter,
            kind_filter,
            required_derives: options.required_derives,
            pub_only: options.pub_only,
            skip_test_items: options.skip_test_items,
            admitted: options.compilations,
        },
    )?;
    // On-point slice 5: a macro output made only of trait impls declares no struct, enum, or
    // union, so it cannot hide a finding.
    let uncertainties = context.uncertainties_without_trait_impl_outputs();
    Ok(proved_output(
        render_derive_findings(findings),
        uncertainties,
        |finding| (finding.file.as_deref(), finding.span),
    ))
}

/// The findings of a granular audit, or its refusal when the scope has a graph uncertainty.
fn refuse_unproved<T>(audit: &'static str, output: ProvedAuditOutput<T>) -> Result<Vec<T>> {
    if output.uncertainties.is_empty() {
        return Ok(output.findings);
    }
    let reasons = output
        .uncertainties
        .iter()
        .map(|uncertainty| format!("{}:{}", uncertainty.capability, uncertainty.reason))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    Err(GraphAuditError::IncompleteCoverage {
        audit,
        uncertainty_count: output.uncertainties.len(),
        reasons,
    }
    .into())
}

/// The uncertainty reasons that cannot change a mut-static, missing-docs, or derive finding:
/// they are about the targets of names (`unresolved_path`, `ambiguous_path`,
/// `incomplete_lookup`), or about the output of a macro (`generated_macro`: a derive adds items
/// and never changes its own item, and an attribute macro that can rewrite the item leaves no
/// node, so it gives no finding).
const ITEM_FACT_SAFE_REASONS: &[&str] = &[
    "unresolved_path",
    "ambiguous_path",
    "incomplete_lookup",
    "generated_macro",
];

/// Keep the findings that no uncertainty can change, and count the others.
///
/// The facts of a mut-static, missing-docs, or derive finding are local to its item: the
/// `static` and its type text, the doc lines and the `pub` of the item's declaration, and the
/// derive list of the item's own attributes. So an uncertainty can change a finding only when:
/// - it is in the same source file, and it has no span (the whole file) or its span overlaps
///   the item; and
/// - its reason can change the syntax of the item: a parse error, an unknown `cfg` or
///   `cfg_attr` (the item or its attribute may not exist), an `include!`, no positive coverage,
///   or a source that changed since the snapshot. The reasons in [`ITEM_FACT_SAFE_REASONS`]
///   cannot. An unknown reason can, which is the fail-closed choice.
///
/// An uncertainty with no file (a compilation or workspace gap) can hide an item, so a miss is
/// not proved, but it cannot change the facts of an item that the graph has. A finding with no
/// file or no span is proved only when the audit has no uncertainty.
fn proved_output<T>(
    findings: Vec<T>,
    uncertainties: Vec<AuditUncertainty>,
    location: impl Fn(&T) -> (Option<&str>, Option<(u32, u32)>),
) -> ProvedAuditOutput<T> {
    let mut by_file: HashMap<&str, Vec<Option<(u32, u32)>>> = HashMap::new();
    for uncertainty in &uncertainties {
        if ITEM_FACT_SAFE_REASONS.contains(&uncertainty.reason.as_str()) {
            continue;
        }
        if let Some(file) = uncertainty.file.as_deref() {
            by_file.entry(file).or_default().push(uncertainty.span);
        }
    }
    let mut proved = Vec::with_capacity(findings.len());
    let mut unproved_findings = 0;
    for finding in findings {
        let is_proved = match location(&finding) {
            (Some(file), Some((start, end))) => !by_file.get(file).is_some_and(|spans| {
                spans.iter().any(|span| {
                    span.is_none_or(|(uncertain_start, uncertain_end)| {
                        uncertain_start < end && start < uncertain_end
                    })
                })
            }),
            _ => uncertainties.is_empty(),
        };
        if is_proved {
            proved.push(finding);
        } else {
            unproved_findings += 1;
        }
    }
    drop(by_file);
    ProvedAuditOutput {
        findings: proved,
        unproved_findings,
        uncertainties,
    }
}

fn render_mut_static_findings(findings: Vec<MutStaticFinding>) -> Vec<MutStaticAuditFinding> {
    findings
        .into_iter()
        .map(|finding| MutStaticAuditFinding {
            item: finding.item.to_hex(),
            qualified_name: finding.qualified_name,
            matched_pattern: finding.matched_pattern,
            type_string: finding.type_string,
            file: finding.file,
            span: finding.span,
        })
        .collect()
}

fn render_missing_docs_findings(
    findings: Vec<docs::MissingDocsFinding>,
) -> Vec<MissingDocsAuditFinding> {
    findings
        .into_iter()
        .map(|finding| MissingDocsAuditFinding {
            target: finding.target.to_hex(),
            qualified_name: finding.qualified_name,
            item_kind: item_kind_display_label(finding.item_kind).to_string(),
            visibility: finding.visibility,
            file: finding.file,
            span: finding.span,
        })
        .collect()
}

fn render_derive_findings(findings: Vec<derive::DeriveFinding>) -> Vec<DeriveAuditFinding> {
    findings
        .into_iter()
        .map(|finding| DeriveAuditFinding {
            target: finding.target.to_hex(),
            qualified_name: finding.qualified_name,
            item_kind: item_kind_display_label(finding.item_kind).to_string(),
            visibility: finding.visibility,
            file: finding.file,
            span: finding.span,
            current_derives: finding.current_derives,
            missing_derives: finding.missing_derives,
        })
        .collect()
}

pub fn resolve_crate_filter(
    snap: &OpenedSnapshot,
    crate_name: Option<&str>,
) -> Result<Option<NodeId>> {
    let Some(qn) = crate_name else {
        return Ok(None);
    };
    let (id, node) = snap
        .lookup_by_qualified_name(qn)?
        .ok_or_else(|| GraphAuditError::UnknownCrateFilter(qn.to_owned()))?;
    let crate_id = match node.kind {
        NodeKind::Crate => id,
        NodeKind::Module => node
            .crate_id
            .or(node.parent_id)
            .ok_or_else(|| anyhow::anyhow!("`{qn}` resolves to a Module with no crate_id"))?,
        other => {
            return Err(GraphAuditError::InvalidCrateFilterKind {
                name: qn.to_owned(),
                kind: other,
            }
            .into());
        }
    };
    Ok(Some(crate_id))
}

#[cfg(test)]
#[path = "../tests/runners_tests.rs"]
mod tests;
