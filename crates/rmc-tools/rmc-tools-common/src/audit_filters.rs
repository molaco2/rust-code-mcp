//! Shared target-kind filters and honest audit counts.

use rmc_graph_query::model::{AuditUncertainty, UnsafeAuditFinding};
use rmc_tools_params_request::{AuditSourceScope, CrateTargetKind};
use std::collections::{BTreeMap, BTreeSet};

/// Normalize an optional target-kind allow-list; empty/`None` means no filter.
/// TM-11: the values are already validated — the request could not have been
/// parsed with an unknown target kind in it.
pub fn normalize_target_kinds(kinds: &Option<Vec<CrateTargetKind>>) -> Option<BTreeSet<String>> {
    kinds.as_ref().and_then(|kinds| {
        if kinds.is_empty() {
            None
        } else {
            Some(kinds.iter().map(|kind| kind.as_str().to_string()).collect())
        }
    })
}

pub fn target_kind_allowed(kind: Option<&str>, allowed: Option<&BTreeSet<String>>) -> bool {
    match allowed {
        None => true,
        Some(set) => {
            let key = kind.unwrap_or("unknown").to_ascii_lowercase();
            set.contains(&key)
        }
    }
}

pub fn count_uncertainties_by_reason(
    uncertainties: &[AuditUncertainty],
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for row in uncertainties {
        *counts.entry(row.reason.clone()).or_default() += 1;
    }
    counts
}

/// The uncertainties by class, `capability:reason` (for example `declarations:generated_macro`).
pub fn count_uncertainties_by_class(
    uncertainties: &[AuditUncertainty],
) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for row in uncertainties {
        *counts
            .entry(format!("{}:{}", row.capability, row.reason))
            .or_default() += 1;
    }
    counts
}

pub fn count_findings_by_target_kind(findings: &[UnsafeAuditFinding]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for finding in findings {
        let key = finding
            .target_kind
            .as_deref()
            .unwrap_or("unknown")
            .to_string();
        *counts.entry(key).or_default() += 1;
    }
    counts
}

pub fn filter_unsafe_findings(
    findings: Vec<UnsafeAuditFinding>,
    allowed_kinds: Option<&BTreeSet<String>>,
    scope: AuditSourceScope,
) -> Vec<UnsafeAuditFinding> {
    findings
        .into_iter()
        .filter(|f| target_kind_allowed(f.target_kind.as_deref(), allowed_kinds))
        .filter(|f| scope.admits_path(&f.file))
        .collect()
}

pub fn filter_uncertainties(
    uncertainties: Vec<AuditUncertainty>,
    scope: AuditSourceScope,
) -> Vec<AuditUncertainty> {
    uncertainties
        .into_iter()
        .filter(|u| match &u.file {
            Some(path) => scope.admits_path(path),
            // Keep file-less uncertainties under every path scope so honesty is
            // not silently lost when a gap is not path-keyed.
            None => true,
        })
        .collect()
}

/// Page uncertainty rows with the shared list default when details are requested.
pub fn page_uncertainties(
    uncertainties: Vec<AuditUncertainty>,
    include_details: bool,
    offset: usize,
    limit: usize,
) -> (Option<Vec<AuditUncertainty>>, usize, usize) {
    let total = uncertainties.len();
    if !include_details {
        return (None, total, 0);
    }
    let page: Vec<_> = uncertainties.into_iter().skip(offset).take(limit).collect();
    let returned = page.len();
    (Some(page), total, returned)
}

#[cfg(test)]
#[path = "../tests/audit_filters_tests.rs"]
mod tests;
