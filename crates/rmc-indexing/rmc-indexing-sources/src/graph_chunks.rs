//! Checked graph facts adapted into physical source chunks.

use anyhow::{Context, Result};
use rmc_engine_chunker::{ChunkContextSource, ChunkSymbol};
use rmc_graph_model::{BindingKind, ItemKind, Node, NodeId, NodeKind, RustEdition};
use rmc_graph_store::OpenedSnapshot;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

#[derive(Debug, Default)]
pub(crate) struct GraphChunkIndex {
    files: HashMap<String, GraphFileChunks>,
    editions: HashMap<String, RustEdition>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct GraphFileChunks {
    pub symbols: Vec<ChunkSymbol>,
    pub imports: Vec<String>,
}

impl GraphChunkIndex {
    pub(crate) fn from_snapshot(snapshot: &OpenedSnapshot) -> Result<Self> {
        let txn = snapshot.read_txn()?;
        let nodes = txn.nodes()?.collect::<Result<BTreeMap<_, _>>>()?;
        let source_files = txn.source_files()?.collect::<Result<Vec<_>>>()?;
        let virtual_files = source_files
            .iter()
            .filter(|(_, fact)| fact.is_virtual())
            .map(|(_, fact)| fact.path.clone())
            .collect::<BTreeSet<_>>();
        let editions = source_files
            .into_iter()
            .filter(|(_, fact)| !fact.is_virtual())
            .filter_map(|(_, fact)| fact.unique_edition().map(|edition| (fact.path, edition)))
            .collect();
        let mut candidates: BTreeMap<(String, u32, u32), Vec<NodeId>> = BTreeMap::new();
        for (id, node) in &nodes {
            if node.kind != NodeKind::Item {
                continue;
            }
            let Some(anchor_id) = txn.source_anchor_id_for_node(*id)? else {
                continue;
            };
            let Some(anchor) = txn.source_anchor(anchor_id)? else {
                continue;
            };
            let Some(file) = node.file.as_ref() else {
                continue;
            };
            // This index is joined to live physical source chunks. Rendered
            // expansion labels cannot become filesystem-backed chunk inputs.
            if virtual_files.contains(file) {
                continue;
            }
            candidates
                .entry((file.clone(), anchor.start, anchor.end))
                .or_default()
                .push(*id);
        }

        let mut selected = BTreeMap::new();
        for (key, ids) in candidates {
            let id = ids
                .into_iter()
                .min_by_key(|id| preference(nodes.get(id), &nodes, *id))
                .context("anchored graph item disappeared")?;
            selected.insert(key, id);
        }

        let mut modules_by_file: HashMap<String, BTreeSet<NodeId>> = HashMap::new();
        let mut files: HashMap<String, GraphFileChunks> = HashMap::new();
        for ((file, start, end), id) in selected {
            let node = nodes.get(&id).context("selected graph item disappeared")?;
            let module_ids = module_ancestors(node, &nodes);
            modules_by_file
                .entry(file.clone())
                .or_default()
                .extend(module_ids.iter().copied());
            let mut outgoing_calls = txn
                .usages_for_consumer_function(id)?
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .filter(|usage| usage.reference_kind.is_callable())
                .filter_map(|usage| {
                    nodes
                        .get(&usage.target)
                        .map(|target| target.qualified_name.clone())
                })
                .collect::<Vec<_>>();
            outgoing_calls.sort();
            outgoing_calls.dedup();
            files.entry(file).or_default().symbols.push(ChunkSymbol {
                name: node.display_name.clone(),
                kind: node
                    .item_kind
                    .map(graph_chunk_kind)
                    .unwrap_or("item")
                    .to_string(),
                module_path: module_ids
                    .iter()
                    .filter_map(|id| nodes.get(id))
                    .filter(|ancestor| ancestor.kind == NodeKind::Module)
                    .map(|ancestor| ancestor.display_name.clone())
                    .collect(),
                docstring: graph_docs(&node.attributes),
                attributes: node.attributes.clone(),
                start_line: 0,
                end_line: 0,
                start_byte: start as usize,
                end_byte: end as usize,
                outgoing_calls,
                semantic_node_id: Some(id.to_hex()),
                context_source: ChunkContextSource::Graph,
            });
        }

        let bindings = txn
            .bindings()?
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .map(|(_, binding)| binding)
            .collect::<Vec<_>>();
        for (file, module_ids) in modules_by_file {
            let mut imports = bindings
                .iter()
                .filter(|binding| {
                    binding.kind != BindingKind::Declared
                        && module_ids.contains(&binding.from_module)
                })
                .map(|binding| {
                    nodes
                        .get(&binding.target)
                        .map(|target| {
                            format!("{} = {}", binding.visible_name, target.qualified_name)
                        })
                        .unwrap_or_else(|| binding.visible_name.clone())
                })
                .collect::<Vec<_>>();
            imports.sort();
            imports.dedup();
            files.entry(file).or_default().imports = imports;
        }
        for file in files.values_mut() {
            file.symbols
                .sort_by_key(|symbol| (symbol.start_byte, symbol.end_byte));
        }
        Ok(Self { files, editions })
    }

    pub(crate) fn file(&self, path: &Path, source: &str) -> Option<GraphFileChunks> {
        let path = path.to_str()?;
        let mut facts = self.files.get(path)?.clone();
        for symbol in &mut facts.symbols {
            if symbol.end_byte > source.len()
                || !source.is_char_boundary(symbol.start_byte)
                || !source.is_char_boundary(symbol.end_byte)
            {
                return None;
            }
            symbol.start_line = line_of_offset(source, symbol.start_byte);
            symbol.end_line = line_of_offset(source, symbol.end_byte.saturating_sub(1));
        }
        Some(facts)
    }

    pub(crate) fn edition(&self, path: &Path) -> Option<RustEdition> {
        self.editions.get(path.to_str()?).copied()
    }
}

fn preference(node: Option<&Node>, nodes: &BTreeMap<NodeId, Node>, id: NodeId) -> (u8, String) {
    let target = node
        .and_then(|node| node.crate_id)
        .and_then(|id| nodes.get(&id))
        .and_then(|krate| krate.crate_target_kind.as_deref());
    let rank = match target {
        Some("lib") => 0,
        Some("bin") => 1,
        Some("unknown") | None => 2,
        Some("example" | "test" | "bench" | "build") => 3,
        Some(_) => 4,
    };
    (rank, id.to_hex())
}

fn module_ancestors(node: &Node, nodes: &BTreeMap<NodeId, Node>) -> Vec<NodeId> {
    let mut current = node.parent_id;
    let mut modules = Vec::new();
    while let Some(id) = current {
        let Some(parent) = nodes.get(&id) else { break };
        if parent.kind == NodeKind::Module {
            modules.push(id);
        }
        current = parent.parent_id;
    }
    modules.reverse();
    modules
}

fn graph_docs(attributes: &[String]) -> Option<String> {
    let docs = attributes
        .iter()
        .filter_map(|attribute| {
            attribute
                .strip_prefix("///")
                .or_else(|| attribute.strip_prefix("//!"))
                .map(str::trim)
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    (!docs.is_empty()).then(|| docs.join("\n"))
}

fn graph_chunk_kind(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Function | ItemKind::AssocFunction | ItemKind::Method => "function",
        ItemKind::Struct => "struct",
        ItemKind::Enum => "enum",
        ItemKind::Union => "union",
        ItemKind::Trait => "trait",
        ItemKind::TypeAlias | ItemKind::AssocType => "type",
        ItemKind::ForeignType => "foreign_type",
        ItemKind::Const | ItemKind::AssocConst => "const",
        ItemKind::Static => "static",
        ItemKind::EnumVariant => "enum_variant",
        ItemKind::MacroDef => "macro",
    }
}

fn line_of_offset(source: &str, offset: usize) -> usize {
    source[..offset.min(source.len())]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count()
        + 1
}
