//! Mut-static audit: pure snapshot queries over recorded `StaticMetadata`.
//!
//! Hosts the [`SnapshotAuditsExt`] extension trait (`static_metadata`,
//! `mut_static_audit`). Moved here from `rmc-graph`'s
//! `graph/query/audits.rs`; syntax-scanning audits share this crate
//! with the unsafe-block audit code. The pattern classifier is
//! [`rmc_graph_model::classify_static_metadata`].

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use rmc_graph_model::{ItemKind, Node, NodeId, NodeKind, StaticMetadata, classify_static_metadata};
use rmc_graph_query::model::MutStaticFinding;
use rmc_graph_store::OpenedSnapshot;

use crate::syntax::coalesce_source_instances;

/// Co-located sort order label for [`SnapshotAuditsExt::mut_static_audit_in`] (`15 I-13`).
pub const ORDER_BY: &str = "qualified_name";

pub trait SnapshotAuditsExt {
    fn static_metadata(&self, target: NodeId) -> Result<Option<StaticMetadata>>;
    fn mut_static_audit(&self) -> Result<Vec<MutStaticFinding>>;
    /// [`mut_static_audit`](Self::mut_static_audit) over the statics of the compilations
    /// `compilations` (crate nodes) only; `None` reads every compilation.
    fn mut_static_audit_in(
        &self,
        compilations: Option<&BTreeSet<NodeId>>,
    ) -> Result<Vec<MutStaticFinding>>;
}

impl SnapshotAuditsExt for OpenedSnapshot {
    /// v10 (Phase 7 Path B): return the recorded `StaticMetadata` for
    /// `target` (a local `static` NodeId), or `None` if no metadata is
    /// present (e.g. the target isn't a `static`, or extraction skipped
    /// it). Single-key typed snapshot lookup, no scan.
    fn static_metadata(&self, target: NodeId) -> Result<Option<StaticMetadata>> {
        let rtxn = self.read_txn()?;
        rtxn.static_metadata(target)
    }

    /// v10 (Phase 7 Path B): workspace-wide audit of every local `static`
    /// item whose `StaticMetadata` matches one of the known global-mutable-
    /// state patterns (`static mut`, `LazyLock<...>`, `OnceLock<...>`,
    /// `OnceCell<...>`). A single static matching multiple patterns
    /// produces multiple findings (e.g. `static mut FOO: LazyLock<...>`
    /// yields two rows).
    ///
    /// Iterates `Item` nodes whose `item_kind == ItemKind::Static`, fetches
    /// each one's `StaticMetadata` via `static_metadata_by_target`, and
    /// classifies via `classify_static_metadata`. Sorted by
    /// `(qualified_name, matched_pattern)` for determinism.
    ///
    /// Limitation: the `lazy_static!` macro is NOT detected — its expansion
    /// produces a generated wrapper type whose name doesn't contain
    /// `LazyLock`. Use `items_with_attribute` or grep for `lazy_static!`
    /// invocations to cover that case.
    fn mut_static_audit(&self) -> Result<Vec<MutStaticFinding>> {
        self.mut_static_audit_in(None)
    }

    fn mut_static_audit_in(
        &self,
        compilations: Option<&BTreeSet<NodeId>>,
    ) -> Result<Vec<MutStaticFinding>> {
        let rtxn = self.read_txn()?;

        // Collect static Item nodes first so the iterator borrow on rtxn
        // is released before per-target metadata lookups.
        let nodes = rtxn.nodes()?.collect::<Result<BTreeMap<NodeId, Node>>>()?;
        let statics = nodes
            .iter()
            .filter(|(_, node)| {
                node.kind == NodeKind::Item && node.item_kind == Some(ItemKind::Static)
            })
            .filter(|(_, node)| {
                compilations.is_none_or(|compilations| {
                    node.crate_id
                        .is_some_and(|compilation| compilations.contains(&compilation))
                })
            })
            .map(|(id, node)| (*id, node.clone()))
            .collect();
        let statics = coalesce_source_instances(&rtxn, &nodes, statics)?;

        let mut out: Vec<MutStaticFinding> = Vec::new();
        for (item_id, item) in statics {
            let Some(meta) = rtxn.static_metadata(item_id)? else {
                continue;
            };
            let matched = classify_static_metadata(&meta);
            for label in matched {
                out.push(MutStaticFinding {
                    item: item_id,
                    qualified_name: item.qualified_name.clone(),
                    matched_pattern: label.to_string(),
                    type_string: meta.type_string.clone(),
                    file: item.file.clone(),
                    span: item.span,
                });
            }
        }
        out.sort_by(|a, b| {
            a.qualified_name
                .cmp(&b.qualified_name)
                .then_with(|| a.matched_pattern.cmp(&b.matched_pattern))
        });
        Ok(out)
    }
}

#[cfg(test)]
#[path = "../tests/statics_tests.rs"]
mod tests;
