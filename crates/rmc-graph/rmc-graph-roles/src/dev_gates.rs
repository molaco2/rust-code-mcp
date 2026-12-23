//! Feature-gated test-support code (`.plans/output-7-fixes.md`, step 5).
//!
//! The planner enables every feature (`cargo metadata --all-features`), so a module or an item
//! behind a feature that only `[dev-dependencies]` edges enable is in the `lib` or `bin`
//! compilation, but a normal build does not have it. The planner records such features in the
//! [`rmc_graph_model::DEV_ONLY_FEATURES_OPTION`] semantic option of the compilation's unit. A
//! module or item of that
//! compilation is gated when one of its own `cfg` attributes is false with those features and
//! `test` off and every other atom as the unit's effective cfg says. A gated module or item, and
//! all code inside it, is test-support code in that compilation. A `cfg` that does not parse, or
//! that the effective cfg does not decide, keeps the production role, and so does a compilation
//! whose unit is not published.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::Result;
use rmc_graph_model::{Node, NodeId, NodeKind, UnitKey, compilation_node_id, unit_dev_only_features};
use syn::punctuated::Punctuated;

use crate::CrateClass;

/// The item and module nodes of `lib` and `bin` compilations that only dev-only features keep.
/// `workspace_hash` names the compilations of the snapshot's workspace
/// ([`rmc_graph_model::workspace_hash`] of its root).
pub(crate) fn dev_gated_nodes(
    rtxn: &rmc_graph_store::GraphReadTxn<'_>,
    nodes: &BTreeMap<NodeId, Node>,
    classes: &BTreeMap<NodeId, CrateClass>,
    workspace_hash: &str,
) -> Result<HashSet<NodeId>> {
    let mut candidates: BTreeMap<NodeId, Vec<NodeId>> = BTreeMap::new();
    for (id, node) in nodes {
        let Some(compilation) = node.crate_id else {
            continue;
        };
        if matches!(node.kind, NodeKind::Item | NodeKind::Module)
            && matches!(
                classes.get(&compilation),
                Some(CrateClass::Library | CrateClass::Program)
            )
            && node.attributes.iter().any(|text| text.contains("cfg"))
        {
            candidates.entry(compilation).or_default().push(*id);
        }
    }
    let mut gated = HashSet::new();
    if candidates.is_empty() {
        return Ok(gated);
    }
    // The published unit of each candidate compilation, by its crate node id.
    let mut units = HashMap::new();
    for unit in rtxn.unit_keys()? {
        let unit = unit?;
        let compilation = compilation_node_id(workspace_hash, &unit);
        if candidates.contains_key(&compilation) {
            units.insert(compilation, unit);
        }
    }
    for (compilation, members) in candidates {
        let Some(cfg) = units.get(&compilation).and_then(ProductionCfg::of) else {
            continue;
        };
        let roots: Vec<&Node> = members
            .iter()
            .filter_map(|id| nodes.get(id))
            .filter(|node| node.attributes.iter().any(|text| cfg.gates(text)))
            .collect();
        if !roots.is_empty() {
            gated.extend(gated_region_nodes(nodes, compilation, &roots));
        }
    }
    Ok(gated)
}

/// The effective cfg of a unit in a normal build: without `test` and without its dev-only
/// features.
struct ProductionCfg {
    atoms: HashSet<(String, Option<String>)>,
    complete: bool,
    dev_only: BTreeSet<String>,
}

impl ProductionCfg {
    fn of(unit: &UnitKey) -> Option<Self> {
        let dev_only = unit_dev_only_features(unit);
        if dev_only.is_empty() {
            return None;
        }
        let atoms = unit
            .config
            .cfg
            .atoms
            .iter()
            .map(|atom| (atom.name.clone(), atom.value.clone()))
            .collect();
        Some(Self {
            atoms,
            complete: unit.config.cfg.complete,
            dev_only,
        })
    }

    /// Whether the attribute `text` is a `cfg` that is false in a normal build.
    fn gates(&self, text: &str) -> bool {
        let Ok(attributes) = syn::parse::Parser::parse_str(syn::Attribute::parse_outer, text) else {
            return false;
        };
        attributes.iter().any(|attribute| {
            attribute.path().is_ident("cfg")
                && attribute
                    .parse_args::<syn::Meta>()
                    .is_ok_and(|predicate| self.truth(&predicate) == Some(false))
        })
    }

    /// The value of a `cfg` predicate, as the explicit-unit cfg truth of the frontend decides it
    /// (`explicit_cfg_truth`), with `test` and the dev-only features false. `None` when it is not
    /// decided.
    fn truth(&self, meta: &syn::Meta) -> Option<bool> {
        let atom = match meta {
            syn::Meta::Path(path) => (path.get_ident()?.to_string(), None),
            syn::Meta::NameValue(value) => {
                let syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(literal),
                    ..
                }) = &value.value
                else {
                    return None;
                };
                (value.path.get_ident()?.to_string(), Some(literal.value()))
            }
            syn::Meta::List(list) => {
                let entries = list
                    .parse_args_with(Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated)
                    .ok()?;
                let values: Vec<Option<bool>> =
                    entries.iter().map(|entry| self.truth(entry)).collect();
                let name = list.path.get_ident()?.to_string();
                return match name.as_str() {
                    "all" if values.contains(&Some(false)) => Some(false),
                    "all" if values.iter().all(|value| *value == Some(true)) => Some(true),
                    "any" if values.contains(&Some(true)) => Some(true),
                    "any" if values.iter().all(|value| *value == Some(false)) => Some(false),
                    "not" if values.len() == 1 => values[0].map(|value| !value),
                    _ => None,
                };
            }
        };
        let atom = (atom.0.trim_start_matches("r#").to_owned(), atom.1);
        if atom.0 == "test" && atom.1.is_none() {
            return Some(false);
        }
        if atom.0 == "feature"
            && atom
                .1
                .as_ref()
                .is_some_and(|feature| self.dev_only.contains(feature))
        {
            return Some(false);
        }
        if self.atoms.contains(&atom) {
            Some(true)
        } else if self.complete {
            Some(false)
        } else {
            None
        }
    }
}

/// The item and module nodes of `compilation` inside a gated root: the root itself, every node
/// inside its span, and every node in the source file of a gated module, also of nested modules.
fn gated_region_nodes(
    nodes: &BTreeMap<NodeId, Node>,
    compilation: NodeId,
    roots: &[&Node],
) -> Vec<NodeId> {
    let members: Vec<(&NodeId, &Node)> = nodes
        .iter()
        .filter(|(_, node)| {
            node.crate_id == Some(compilation)
                && matches!(node.kind, NodeKind::Item | NodeKind::Module)
        })
        .collect();
    let mut spans: Vec<(String, (u32, u32))> = roots
        .iter()
        .filter_map(|root| Some((root.file.clone()?, root.span?)))
        .collect();
    let mut files: HashSet<String> = HashSet::new();
    let inside = |spans: &[(String, (u32, u32))], files: &HashSet<String>, node: &Node| {
        node.file.as_ref().is_some_and(|file| {
            files.contains(file)
                || node.span.is_some_and(|(start, end)| {
                    spans.iter().any(|(gated, (gated_start, gated_end))| {
                        gated == file && *gated_start <= start && end <= *gated_end
                    })
                })
        })
    };
    // A gated module's file holds only gated code; nested modules add their files in turn.
    loop {
        let before = files.len();
        for (_, node) in &members {
            if node.kind == NodeKind::Module && inside(&spans, &files, node) {
                if let Some(source) = &node.module_source_file {
                    if node.file.as_ref() != Some(source) {
                        files.insert(source.clone());
                    }
                }
            }
        }
        if files.len() == before {
            break;
        }
    }
    spans.retain(|(file, _)| !files.contains(file));
    members
        .iter()
        .filter(|(_, node)| inside(&spans, &files, node))
        .map(|(id, _)| **id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(atoms: &[(&str, Option<&str>)], complete: bool, dev_only: &[&str]) -> ProductionCfg {
        ProductionCfg {
            atoms: atoms
                .iter()
                .map(|(name, value)| ((*name).to_owned(), value.map(str::to_owned)))
                .collect(),
            complete,
            dev_only: dev_only.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    #[test]
    fn a_cfg_gates_only_when_it_is_false_without_test_and_the_dev_only_features() {
        let unit = cfg(
            &[
                ("feature", Some("test-support")),
                ("feature", Some("std")),
                ("unix", None),
            ],
            true,
            &["test-support"],
        );
        assert!(unit.gates("#[cfg(any(test, feature = \"test-support\"))]"));
        assert!(unit.gates("#[cfg(feature = \"test-support\")]"));
        assert!(unit.gates("#[cfg(all(unix, feature = \"test-support\"))]"));
        assert!(!unit.gates("#[cfg(any(unix, feature = \"test-support\"))]"));
        assert!(!unit.gates("#[cfg(feature = \"std\")]"));
        assert!(!unit.gates("#[cfg(not(test))]"));
        assert!(!unit.gates("#[derive(Debug)]"));
        assert!(!unit.gates("/// cfg(feature = \"test-support\")"));
        assert!(!unit.gates("#[cfg(any(test, feature = \"test-support\")"));
        // A partial cfg decides an unknown atom as unknown, not false.
        let partial = cfg(&[("feature", Some("test-support"))], false, &["test-support"]);
        assert!(!partial.gates("#[cfg(any(my_flag, feature = \"test-support\"))]"));
        assert!(partial.gates("#[cfg(all(my_flag, feature = \"test-support\"))]"));
    }
}
