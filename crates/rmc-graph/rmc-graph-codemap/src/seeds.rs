//! Codemap-local DTO for search-derived seed hits, plus seed-resolution helpers.
//!
//! `build_codemap` originally accepted a search-result type directly, baking a
//! `graph → search` edge into the graph layer. PR 12 introduced the `SeedHit`
//! DTO so the tools-side endpoint maps its BM25 chunk hits (and graph-KNN hits)
//! into `SeedHit`s before calling the algorithm, keeping the graph layer
//! search-independent.
//!
//! The path/span helpers (`canonicalize_and_strip`,
//! `enclosing_item_for_line_range`) now live in the unified
//! `rmc_graph_query::resolve` funnel; this layer routes through it.

use std::collections::HashSet;
use std::path::PathBuf;

use rmc_graph_model::NodeId;
use rmc_graph_query::resolve;
use rmc_graph_roles::{RoleFilter, RoleMap};
use rmc_graph_store::OpenedSnapshot;

/// Canonical representative of any graph node: crate copies collapse via
/// [`RoleMap::crate_representative`], item and module copies via
/// [`RoleMap::representative`], and all other node kinds return `id`.
#[must_use]
pub(crate) fn canonical_node_id(roles: &RoleMap, id: NodeId) -> NodeId {
    let crate_rep = roles.crate_representative(id);
    if crate_rep != id {
        crate_rep
    } else {
        roles.representative(id)
    }
}

/// Return `true` when `id` (canonicalized via [`canonical_node_id`]) satisfies
/// `filter`.
///
/// Checks [`RoleMap::compilation`] first so crate nodes resolve to their
/// compilation role (`TestTarget` -> `Test`, `TestSupport` library ->
/// `TestSupport`) and falls back to [`RoleMap::role_of_node`] for items,
/// modules, and non-crate nodes (`ExternalSymbol`, etc. -> `Unknown`).
#[must_use]
pub(crate) fn node_admitted(roles: &RoleMap, filter: RoleFilter, id: NodeId) -> bool {
    let id = canonical_node_id(roles, id);
    let role = roles
        .compilation(id)
        .map_or_else(|| roles.role_of_node(id), |comp| comp.role);
    filter.admits(role)
}

/// One search-hit normalized to a codemap seed.
///
/// Carries only the subset of fields the codemap algorithm reads from a search
/// hit: the file path and 1-indexed line range (for chunk-to-item resolution)
/// and the relevance score.
///
/// `file_path` may be the workspace-relative path stored in BM25 or an absolute
/// path under the admitted workspace. The unified resolver validates both.
#[derive(Debug, Clone)]
pub struct SeedHit {
    pub file_path: PathBuf,
    pub line_start: u32,
    pub line_end: u32,
    pub score: f32,
}

/// Resolve qualified-name seeds. Names that don't resolve become diagnostics
/// (`"unresolved seed: <name>"`); no RA fallback. When the leaf fails but the
/// parent path has a `Module` node with that qualified name, the diagnostic
/// is enriched with a hint so a user can distinguish "leaf is private / not
/// indexed" from a straight typo.
pub(crate) fn resolve_override_seeds(
    snap: &OpenedSnapshot,
    roles: &RoleMap,
    names: &[String],
    diagnostics: &mut Vec<String>,
) -> anyhow::Result<HashSet<NodeId>> {
    let mut seeds: HashSet<NodeId> = HashSet::new();
    for qn in names {
        match resolve::resolve_qualified_name(snap, qn)? {
            Some(nid) => {
                seeds.insert(canonical_node_id(roles, nid));
            }
            None => {
                let hint: &'static str = if let Some((parent, _)) = qn.rsplit_once("::") {
                    if snap.has_module_with_qualified_name(parent)? {
                        " (parent module resolves; leaf likely private or not indexed)"
                    } else {
                        ""
                    }
                } else {
                    ""
                };
                diagnostics.push(format!("unresolved seed: {qn}{hint}"));
            }
        }
    }
    Ok(seeds)
}

/// Resolve a single search hit to the smallest enclosing callable/type Item, or
/// `None` if it doesn't snap (file not in snapshot, line range unresolvable, or
/// enclosing item is neither callable nor type). The per-hit counterpart of
/// [`resolve_search_hits_to_node_scores`], used by `search` to split BM25 hits
/// into graph-snapped vs keyword-only.
pub fn resolve_hit_to_node(snap: &OpenedSnapshot, hit: &SeedHit) -> anyhow::Result<Option<NodeId>> {
    let Some(nid) = resolve::resolve_file_line(snap, &hit.file_path, hit.line_start, hit.line_end)?
    else {
        return Ok(None);
    };
    let roles = RoleMap::for_snapshot(snap)?;
    let rep = roles.representative(nid);
    let Some(rtxn) = snap.read_txn().ok() else {
        return Ok(None);
    };
    let Some(node) = snap.node(&rtxn, rep).ok().flatten() else {
        return Ok(None);
    };
    Ok(node
        .item_kind
        .is_some_and(|k| k.is_callable() || k.is_type())
        .then_some(rep))
}

/// On-point slice 5b (defect `03 I-8`): the smallest item of any kind (a const, a static, a
/// variant, a callable, a type) that encloses a hit, or `None` (no item there: a module-level
/// line, a file the snapshot does not hold). An exact literal search names the item of each
/// match; [`resolve_hit_to_node`] keeps only callables and types, the useful codemap seeds, so
/// a match on a const's own line had no item.
pub fn resolve_hit_to_item(snap: &OpenedSnapshot, hit: &SeedHit) -> anyhow::Result<Option<NodeId>> {
    let Some(nid) = resolve::resolve_file_line(snap, &hit.file_path, hit.line_start, hit.line_end)?
    else {
        return Ok(None);
    };
    let roles = RoleMap::for_snapshot(snap)?;
    let rep = roles.representative(nid);
    let Some(rtxn) = snap.read_txn().ok() else {
        return Ok(None);
    };
    let Some(node) = snap.node(&rtxn, rep).ok().flatten() else {
        return Ok(None);
    };
    Ok((node.kind == rmc_graph_model::NodeKind::Item).then_some(rep))
}

/// Role-filtered canonical seed scores resolved from BM25 [`SeedHit`]s.
#[derive(Debug, Default)]
pub struct ResolvedSearchSeeds {
    /// Summed BM25 relevance score per admitted canonical callable/type item.
    pub scores: std::collections::HashMap<NodeId, f32>,
    /// Distinct canonical callable/type items dropped by the active [`RoleFilter`].
    pub excluded_count: usize,
}

/// Snap search-hit chunks to role-filtered canonical seed scores. Each hit's
/// 1-indexed line range is resolved to the smallest enclosing graph Item,
/// canonicalized via [`RoleMap::representative`], and filtered by `role_filter`;
/// only items that are callable or type-shaped are kept (a const-literal hit is
/// not a useful codemap seed). Hits from uncompiled `.rs` files lacking a sealed
/// source fact (`ErrorKind::NotFound`) are skipped while other I/O and path
/// errors propagate. Scores for hits resolving to the same canonical item are
/// summed.
///
/// This is the narrow public entry the tools layer uses to turn BM25 chunk hits
/// into codemap seeds without reaching into seed internals.
pub fn resolve_search_hits_to_node_scores(
    snap: &OpenedSnapshot,
    hits: &[SeedHit],
    role_filter: RoleFilter,
) -> anyhow::Result<ResolvedSearchSeeds> {
    let mut scores: std::collections::HashMap<NodeId, f32> = std::collections::HashMap::new();
    let mut excluded: HashSet<NodeId> = HashSet::new();
    let roles = RoleMap::for_snapshot(snap)?;
    let Ok(rtxn) = snap.read_txn() else {
        return Ok(ResolvedSearchSeeds::default());
    };
    for hit in hits {
        let nid =
            match resolve::resolve_file_line(snap, &hit.file_path, hit.line_start, hit.line_end) {
                Ok(Some(nid)) => nid,
                Ok(None) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
        let rep = roles.representative(nid);
        let Some(node) = snap.node(&rtxn, rep).ok().flatten() else {
            continue;
        };
        let kind_ok = node
            .item_kind
            .is_some_and(|k| k.is_callable() || k.is_type());
        if !kind_ok {
            continue;
        }
        if !node_admitted(&roles, role_filter, rep) {
            excluded.insert(rep);
            continue;
        }
        *scores.entry(rep).or_insert(0.0) += hit.score;
    }
    Ok(ResolvedSearchSeeds {
        scores,
        excluded_count: excluded.len(),
    })
}

#[cfg(test)]
#[path = "../tests/seeds_tests.rs"]
mod tests;
