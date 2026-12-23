//! One row for each item: the collapse of per-compilation copies at query time (on-point slice
//! 3a, proposal 9.1).
//!
//! The graph keeps one node for each compilation of an item (a library and its `cfg(test)` copy),
//! with the facts of that compilation. A list that a reader sees gives one row for all copies of
//! one site, by the copy index of the role map ([`RoleMap::site_key`], [`RoleMap::copies_of`]):
//! - a call site keeps the row of its production copy (`lib`, `bin`, `build`, `example`, `test`,
//!   `bench`, by the caller, then by the callee) and the union of the target kinds of its side
//!   over every copy ([`CollapsedCall::kinds`]): a call in a library is compiled in the library
//!   and in its cargo-test copy, so it is `lib` and `test`. The `caller_target_kinds` filter
//!   matches the row's home kinds ([`home_kinds`], on-point slice 3b), not the whole union;
//! - a reference site keeps the row of the copy whose consumer module represents its class;
//! - an import keeps the binding of the module that represents its class.

use std::collections::{BTreeMap, BTreeSet};

use rmc_graph_model::{Binding, NodeId, Usage};
use rmc_graph_query::model::{EnrichedCallSite, compare_call_sites_production_first};
use rmc_graph_roles::{RoleMap, SiteKey};

/// The side of a call list whose rows are collapsed: the callers of a focus, or its callees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallSide {
    Caller,
    Callee,
}

/// One row of a collapsed call list: the kept copy, and the target kinds of its side when its
/// copies are in more than one kind (else empty: the row's own kind).
#[derive(Debug, Clone)]
pub(crate) struct CollapsedCall {
    pub(crate) site: EnrichedCallSite,
    pub(crate) kinds: Vec<String>,
}

/// The identity of one call row in a list, for the side tables of a [`crate::CallSlice`].
pub(crate) type CallRowKey = (String, u32, u32, Option<String>);

pub(crate) fn call_row_key(site: &EnrichedCallSite) -> CallRowKey {
    (
        site.file.clone(),
        site.start,
        site.end,
        site.caller_qualified_name.clone(),
    )
}

/// One row for each call site of `sites` and each name on `side` (the copies of one site have one
/// [`SiteKey`]).
pub(crate) fn collapse_call_sites(
    sites: Vec<EnrichedCallSite>,
    roles: &RoleMap,
    side: CallSide,
) -> Vec<CollapsedCall> {
    let mut groups: BTreeMap<(SiteKey, Option<String>), Vec<EnrichedCallSite>> = BTreeMap::new();
    for site in sites {
        let name = match side {
            CallSide::Caller => site.caller_qualified_name.clone(),
            CallSide::Callee => Some(site.callee_qualified_name.clone()),
        };
        groups
            .entry((roles.site_key(&site.file, (site.start, site.end)), name))
            .or_default()
            .push(site);
    }
    groups
        .into_values()
        .map(|mut rows| {
            rows.sort_by(compare_call_sites_production_first);
            let kinds = side_kinds(&rows, side);
            let site = rows.swap_remove(0);
            CollapsedCall { site, kinds }
        })
        .collect()
}

/// The target kinds of `side` over every copy of one site, sorted. Empty when there is one kind
/// (the row's own).
fn side_kinds(rows: &[EnrichedCallSite], side: CallSide) -> Vec<String> {
    let kinds: BTreeSet<&str> = rows
        .iter()
        .map(|row| {
            match side {
                CallSide::Caller => row.caller_target_kind.as_deref(),
                CallSide::Callee => row.callee_target_kind.as_deref(),
            }
            .unwrap_or("unknown")
        })
        .collect();
    if kinds.len() > 1 {
        kinds.into_iter().map(str::to_owned).collect()
    } else {
        Vec::new()
    }
}

/// The home target kinds of a row whose copies are in `kinds` (on-point slice 3b): the kinds of
/// its production copies (`lib`, `bin`, `build`, `example`, `bench`, ...), or `test` when every
/// copy is in a test build (`cfg(test)` code, a test target).
///
/// Every production item is also compiled in its cargo-test copy, so the union of an item's
/// kinds holds `test` for every library item. A filter on that union cannot tell test code from
/// production code: `["test"]` would keep every library caller. A filter on the home kinds can:
/// `["test"]` keeps the callers that exist only in test builds, `["lib"]` the library callers.
#[must_use]
pub(crate) fn home_kinds(kinds: &[String]) -> Vec<String> {
    let production: Vec<String> = kinds
        .iter()
        .filter(|kind| !kind.eq_ignore_ascii_case("test"))
        .map(|kind| kind.to_ascii_lowercase())
        .collect();
    if production.is_empty() {
        kinds.iter().map(|kind| kind.to_ascii_lowercase()).collect()
    } else {
        production
    }
}

/// One row of a collapsed usage list: the kept copy, and every compilation (`crate_id`) that
/// emitted a raw usage collapsed into this site (for [`RoleMap::site_role`]).
#[derive(Debug, Clone)]
pub(crate) struct CollapsedUsage {
    pub(crate) usage: Usage,
    pub(crate) crates: Vec<NodeId>,
}

/// One usage for each consumer module class, reference site, and reference kind: the copy whose
/// consumer module represents its class (the production copy), else the lowest consumer module
/// id, together with every compilation (`crate_id`) that held a collapsed copy of the site.
pub(crate) fn collapse_usages(usages: Vec<Usage>, roles: &RoleMap) -> Vec<CollapsedUsage> {
    let mut groups: BTreeMap<(NodeId, SiteKey, String), (Usage, BTreeSet<NodeId>)> =
        BTreeMap::new();
    let rank = |usage: &Usage| {
        (
            roles.representative(usage.consumer_module) != usage.consumer_module,
            usage.consumer_module,
        )
    };
    for usage in usages {
        let consumer = roles.representative(usage.consumer_module);
        let crate_id = roles.crate_of_node(usage.consumer_module);
        let key = (
            consumer,
            roles.site_key(&usage.file, (usage.start, usage.end)),
            format!("{:?}", usage.reference_kind),
        );
        match groups.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                let mut crates = BTreeSet::new();
                if let Some(crate_id) = crate_id {
                    crates.insert(crate_id);
                }
                slot.insert((usage, crates));
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let (current, crates) = slot.get_mut();
                if let Some(crate_id) = crate_id {
                    crates.insert(crate_id);
                }
                if rank(&usage) < rank(current) {
                    *current = usage;
                }
            }
        }
    }
    groups
        .into_values()
        .map(|(usage, crates)| CollapsedUsage {
            usage,
            crates: crates.into_iter().collect(),
        })
        .collect()
}

/// One binding for each importing module class, name, namespace and kind: the binding of the
/// module that represents its class, else the lowest module id.
pub(crate) fn collapse_bindings(bindings: Vec<Binding>, roles: &RoleMap) -> Vec<Binding> {
    let mut groups: BTreeMap<(NodeId, String, String, String), Binding> = BTreeMap::new();
    let rank = |binding: &Binding| {
        (
            roles.representative(binding.from_module) != binding.from_module,
            binding.from_module,
        )
    };
    for binding in bindings {
        let key = (
            roles.representative(binding.from_module),
            binding.visible_name.clone(),
            format!("{:?}", binding.namespace),
            format!("{:?}", binding.kind),
        );
        match groups.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(binding);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if rank(&binding) < rank(slot.get()) {
                    slot.insert(binding);
                }
            }
        }
    }
    groups.into_values().collect()
}

#[cfg(test)]
#[path = "../tests/copies_tests.rs"]
mod tests;
