//! Embedding input document seam.
//!
//! One policy-driven rendering path feeds all cache reads/writes that touch
//! source text. Oversized callable bodies are split into multiple `SplitBody`
//! units; downstream ranking aggregates those units back to their owning
//! `NodeId`.

use std::cell::RefCell;
use std::collections::HashMap;

use rmc_engine_embeddings::EmbeddingBackend;
use rmc_graph_model::{
    EMBEDDING_UNIT_ORDINAL_V1, EmbeddingUnitKind, FunctionSignature, ItemKind, Node, NodeId,
    NodeKind, StaticMetadata,
};
use rmc_graph_store::{GraphReadTxn, OpenedSnapshot};
use rmc_workspace_fs::{MAX_READ_BYTES, WorkspaceFs, WorkspaceRel};
use sha2::{Digest, Sha256};

#[path = "input_text.rs"]
mod text;

use text::{
    compare_nodes_by_source, declaration_summary, estimate_tokens, estimated_split_total,
    item_kind_name, node_kind_name, parent_context_label, render_attribute_context,
    render_function_signature, render_static_metadata, source_callable_signature,
    split_by_estimated_tokens, split_identifier_words, truncate_to_estimated_tokens,
    value_declaration_summary, value_declaration_summary_for_child,
};

const DETACHED_RENDER_MAX_LEN: usize = 8192;
const MAX_LISTED_CHILDREN: usize = 32;
const MAX_PARENT_CONTEXT_DEPTH: usize = 4;

/// Reserved `unit_ordinal` for the body-free callable summary (`EmbeddingUnitKind::Signature`)
/// unit emitted alongside a callable's `Body` (`0`) or `SplitBody` (`0..u16::MAX`) units.
///
/// Keeping `Body` at `EMBEDDING_UNIT_ORDINAL_V1` (`0`) with byte-identical text lets all
/// previously cached callable body vectors carry over without re-embedding, while `u16::MAX`
/// stays disjoint from every split-body ordinal (`0..u16::MAX`).
pub const CALLABLE_SUMMARY_UNIT_ORDINAL: u16 = u16::MAX;
const MAX_SPLIT_BODY_UNITS: usize = CALLABLE_SUMMARY_UNIT_ORDINAL as usize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingInput {
    pub unit_kind: EmbeddingUnitKind,
    pub unit_ordinal: u16,
    pub split_part: u16,
    pub split_total: u16,
    pub truncated: bool,
    pub text: String,
    pub input_hash: [u8; 16],
}

/// Snapshot-backed renderer for embedding inputs.
///
/// The renderer owns the active profile budget and reads graph metadata
/// directly from the snapshot store: parent/child nodes, function signatures,
/// static metadata, attributes/docs, and workspace source slices. It
/// deliberately depends only on graph-model/store types, not graph-query DTOs.
pub struct EmbeddingRenderContext<'snap> {
    snap: Option<&'snap OpenedSnapshot>,
    workspace: Option<WorkspaceFs>,
    max_len: usize,
    emit_split_units: bool,
    file_cache: RefCell<HashMap<String, Option<String>>>,
}

impl<'snap> EmbeddingRenderContext<'snap> {
    pub fn from_snapshot(snap: &'snap OpenedSnapshot, backend: &EmbeddingBackend) -> Self {
        Self::from_snapshot_for_max_len(snap, backend.max_len)
    }

    pub fn from_snapshot_for_max_len(snap: &'snap OpenedSnapshot, max_len: usize) -> Self {
        Self {
            snap: Some(snap),
            workspace: Some(snap.workspace().clone()),
            max_len: max_len.max(1),
            emit_split_units: true,
            file_cache: RefCell::new(HashMap::new()),
        }
    }

    pub fn set_max_len(&mut self, max_len: usize) {
        self.max_len = max_len.max(1);
    }

    pub fn clear_file_cache(&self) {
        self.file_cache.borrow_mut().clear();
    }

    /// True iff `file`'s `start..end` slice exists and has at least one non-whitespace character.
    ///
    /// Exact eligibility check matching `!embedding_inputs(rtxn, node)?.is_empty()` without
    /// allocating the slice or rendering prompt text.
    pub fn has_non_empty_slice(&self, file: &str, start: u32, end: u32) -> bool {
        self.ensure_source_file(file);
        let cache = self.file_cache.borrow();
        let Some(Some(content)) = cache.get(file) else {
            return false;
        };
        content
            .get(start as usize..end as usize)
            .is_some_and(|slice| !slice.trim().is_empty())
    }

    fn detached(max_len: usize) -> Self {
        Self {
            snap: None,
            workspace: None,
            max_len: max_len.max(1),
            emit_split_units: true,
            file_cache: RefCell::new(HashMap::new()),
        }
    }

    pub fn embedding_inputs(
        &self,
        rtxn: &GraphReadTxn<'_>,
        node: &Node,
    ) -> anyhow::Result<Vec<EmbeddingInput>> {
        if let Some(snap) = self.snap {
            snap.validate_read_txn(rtxn)?;
        }
        let Some(source_slice) = self.source_slice(node) else {
            return Ok(Vec::new());
        };
        self.render_node(Some(rtxn), node, &source_slice)
    }

    pub fn source_slice(&self, node: &Node) -> Option<String> {
        let file = node.file.as_deref()?;
        let (start, end) = node.span?;
        self.ensure_source_file(file);
        let cache = self.file_cache.borrow();
        let content = cache.get(file)?.as_ref()?;
        content
            .get(start as usize..end as usize)
            .map(str::to_string)
    }

    fn ensure_source_file(&self, file: &str) {
        if self.file_cache.borrow().contains_key(file) {
            return;
        }

        let physical = || {
            WorkspaceRel::new(file).ok().and_then(|relative| {
                let bytes = self
                    .workspace
                    .as_ref()?
                    .read_bounded(&relative, MAX_READ_BYTES)
                    .ok()?
                    .into_bytes();
                String::from_utf8(bytes).ok()
            })
        };
        let loaded = if let Some(snapshot) = self.snap {
            let id = rmc_graph_model::SourceFileId::from_components(&[
                &snapshot.manifest().workspace_hash,
                "source-file",
                file,
            ]);
            match snapshot.source_file(id) {
                Ok(Some(source)) if source.is_virtual() => source.virtual_text().map(str::to_owned),
                Ok(Some(_)) => physical(),
                Ok(None) | Err(_) => None,
            }
        } else {
            physical()
        };
        self.file_cache
            .borrow_mut()
            .insert(file.to_string(), loaded);
    }

    fn render_node(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source_slice: &str,
    ) -> anyhow::Result<Vec<EmbeddingInput>> {
        let source = source_slice.trim();
        if source.is_empty() {
            return Ok(Vec::new());
        }

        match (node.kind, node.item_kind) {
            (_, Some(ItemKind::Function | ItemKind::Method | ItemKind::AssocFunction)) => {
                let body_text = self.render_callable(rtxn, node, source)?;
                let mut units = self.units_for_text(EmbeddingUnitKind::Body, body_text);
                let summary_text = self.render_callable_summary(rtxn, node, source)?;
                units.push(self.single_unit_for_text(
                    EmbeddingUnitKind::Signature,
                    CALLABLE_SUMMARY_UNIT_ORDINAL,
                    summary_text,
                ));
                Ok(units)
            }
            (
                _,
                Some(
                    ItemKind::Struct
                    | ItemKind::Enum
                    | ItemKind::Union
                    | ItemKind::Trait
                    | ItemKind::TypeAlias
                    | ItemKind::ForeignType
                    | ItemKind::AssocType,
                ),
            ) => Ok(self.units_for_text(
                EmbeddingUnitKind::Signature,
                self.render_type_signature(rtxn, node, source)?,
            )),
            (
                _,
                Some(
                    ItemKind::EnumVariant
                    | ItemKind::Const
                    | ItemKind::Static
                    | ItemKind::AssocConst,
                ),
            ) => Ok(self.units_for_text(
                EmbeddingUnitKind::Signature,
                self.render_value_signature(rtxn, node, source)?,
            )),
            (NodeKind::Module, _) => Ok(self.units_for_text(
                EmbeddingUnitKind::ContainerSummary,
                self.render_container_summary(rtxn, node, source)?,
            )),
            _ => Ok(self.units_for_text(
                EmbeddingUnitKind::Body,
                self.render_fallback(rtxn, node, source)?,
            )),
        }
    }

    fn render_callable(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source: &str,
    ) -> anyhow::Result<String> {
        let mut lines = Vec::new();
        lines.push(format!("qualified_name: {}", node.qualified_name));
        lines.push(format!("item_kind: {}", item_kind_name(node.item_kind)));
        lines.extend(self.render_parent_context(rtxn, node)?);
        lines.extend(render_attribute_context(&node.attributes));
        lines.push(format!(
            "signature: {}",
            self.callable_signature(rtxn, node, source)?
        ));
        lines.push("body:".to_string());
        lines.push(source.to_string());
        Ok(lines.join("\n"))
    }

    fn render_callable_summary(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source: &str,
    ) -> anyhow::Result<String> {
        let mut lines = Vec::new();
        lines.push(format!("qualified_name: {}", node.qualified_name));
        let name_words = split_identifier_words(&node.display_name);
        let path_words = split_identifier_words(&node.qualified_name);
        if !name_words.is_empty() {
            lines.push(format!("name_words: {name_words}"));
        }
        if !path_words.is_empty() && path_words != name_words {
            lines.push(format!("path_words: {path_words}"));
        }
        lines.push(format!("item_kind: {}", item_kind_name(node.item_kind)));
        lines.extend(self.render_parent_context(rtxn, node)?);
        lines.extend(render_attribute_context(&node.attributes));
        lines.push(format!(
            "signature: {}",
            self.callable_signature(rtxn, node, source)?
        ));
        Ok(lines.join("\n"))
    }

    fn render_type_signature(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source: &str,
    ) -> anyhow::Result<String> {
        let mut lines = Vec::new();
        lines.push(format!("qualified_name: {}", node.qualified_name));
        lines.push(format!("item_kind: {}", item_kind_name(node.item_kind)));
        lines.extend(self.render_parent_context(rtxn, node)?);
        lines.extend(render_attribute_context(&node.attributes));
        lines.push(format!("declaration: {}", declaration_summary(source)));

        let children = self.child_nodes(rtxn, node.id)?;
        if !children.is_empty() {
            lines.push("members:".to_string());
            for child in children.iter().take(MAX_LISTED_CHILDREN) {
                lines.push(format!("- {}", self.member_summary(rtxn, child)?));
            }
            if children.len() > MAX_LISTED_CHILDREN {
                lines.push(format!(
                    "- ... {} more",
                    children.len() - MAX_LISTED_CHILDREN
                ));
            }
        }
        Ok(lines.join("\n"))
    }

    fn render_value_signature(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source: &str,
    ) -> anyhow::Result<String> {
        let mut lines = Vec::new();
        lines.push(format!("qualified_name: {}", node.qualified_name));
        lines.push(format!("item_kind: {}", item_kind_name(node.item_kind)));
        lines.extend(self.render_parent_context(rtxn, node)?);
        lines.extend(render_attribute_context(&node.attributes));
        if node.item_kind == Some(ItemKind::Static) {
            if let Some(metadata) = self.static_metadata(rtxn, node.id)? {
                lines.push(format!(
                    "static_metadata: {}",
                    render_static_metadata(node, &metadata)
                ));
            }
        }
        lines.push(format!(
            "declaration: {}",
            value_declaration_summary(node, source)
        ));
        Ok(lines.join("\n"))
    }

    fn render_container_summary(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source: &str,
    ) -> anyhow::Result<String> {
        let mut lines = Vec::new();
        lines.push(format!("qualified_name: {}", node.qualified_name));
        lines.push(format!("node_kind: {}", node_kind_name(node.kind)));
        lines.extend(self.render_parent_context(rtxn, node)?);
        lines.extend(render_attribute_context(&node.attributes));
        lines.push(format!("declaration: {}", declaration_summary(source)));

        let children = self.child_nodes(rtxn, node.id)?;
        if !children.is_empty() {
            lines.push("members:".to_string());
            for child in children.iter().take(MAX_LISTED_CHILDREN) {
                lines.push(format!("- {}", self.member_summary(rtxn, child)?));
            }
            if children.len() > MAX_LISTED_CHILDREN {
                lines.push(format!(
                    "- ... {} more",
                    children.len() - MAX_LISTED_CHILDREN
                ));
            }
        }
        Ok(lines.join("\n"))
    }

    fn render_fallback(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source: &str,
    ) -> anyhow::Result<String> {
        let mut lines = Vec::new();
        lines.push(format!("qualified_name: {}", node.qualified_name));
        lines.push(format!("node_kind: {}", node_kind_name(node.kind)));
        lines.push(format!("item_kind: {}", item_kind_name(node.item_kind)));
        lines.extend(self.render_parent_context(rtxn, node)?);
        lines.extend(render_attribute_context(&node.attributes));
        lines.push("source:".to_string());
        lines.push(source.to_string());
        Ok(lines.join("\n"))
    }

    fn callable_signature(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
        source: &str,
    ) -> anyhow::Result<String> {
        if let Some(signature) = self.function_signature(rtxn, node.id)? {
            return Ok(render_function_signature(node, &signature));
        }
        Ok(source_callable_signature(source).unwrap_or_else(|| declaration_summary(source)))
    }

    fn member_summary(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        child: &Node,
    ) -> anyhow::Result<String> {
        let source = self.source_slice(child);
        match child.item_kind {
            Some(ItemKind::Function | ItemKind::Method | ItemKind::AssocFunction) => {
                let signature = match source.as_deref() {
                    Some(source) => self.callable_signature(rtxn, child, source)?,
                    None => self
                        .function_signature(rtxn, child.id)?
                        .map(|signature| render_function_signature(child, &signature))
                        .unwrap_or_else(|| child.display_name.clone()),
                };
                Ok(format!("{} {}", item_kind_name(child.item_kind), signature))
            }
            Some(ItemKind::EnumVariant) => Ok(format!(
                "{} {}",
                item_kind_name(child.item_kind),
                child.display_name
            )),
            Some(ItemKind::Static) => {
                if let Some(metadata) = self.static_metadata(rtxn, child.id)? {
                    Ok(format!(
                        "{} {}",
                        item_kind_name(child.item_kind),
                        render_static_metadata(child, &metadata)
                    ))
                } else {
                    Ok(format!(
                        "{} {}",
                        item_kind_name(child.item_kind),
                        source
                            .as_deref()
                            .map(value_declaration_summary_for_child)
                            .unwrap_or_else(|| child.display_name.clone())
                    ))
                }
            }
            Some(
                ItemKind::Const
                | ItemKind::AssocConst
                | ItemKind::AssocType
                | ItemKind::Struct
                | ItemKind::Enum
                | ItemKind::Union
                | ItemKind::Trait
                | ItemKind::TypeAlias
                | ItemKind::ForeignType
                | ItemKind::MacroDef,
            ) => Ok(format!(
                "{} {}",
                item_kind_name(child.item_kind),
                source
                    .as_deref()
                    .map(declaration_summary)
                    .unwrap_or_else(|| child.display_name.clone())
            )),
            None => Ok(format!(
                "{} {}",
                node_kind_name(child.kind),
                child.qualified_name
            )),
        }
    }

    fn render_parent_context(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
    ) -> anyhow::Result<Vec<String>> {
        let parents = self.parent_chain(rtxn, node)?;
        if parents.is_empty() {
            return Ok(Vec::new());
        }
        let path = parents
            .iter()
            .rev()
            .map(parent_context_label)
            .collect::<Vec<_>>()
            .join(" -> ");
        Ok(vec![format!("parent_context: {path}")])
    }

    fn parent_chain(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node: &Node,
    ) -> anyhow::Result<Vec<Node>> {
        let Some((_snap, rtxn)) = self.snapshot_txn(rtxn) else {
            return Ok(Vec::new());
        };

        let mut out = Vec::new();
        let mut next = node.parent_id;
        for _ in 0..MAX_PARENT_CONTEXT_DEPTH {
            let Some(parent_id) = next else {
                break;
            };
            let Some(parent) = rtxn.node(parent_id)? else {
                break;
            };
            next = parent.parent_id;
            out.push(parent);
        }
        Ok(out)
    }

    fn child_nodes(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        parent_id: NodeId,
    ) -> anyhow::Result<Vec<Node>> {
        let Some((_snap, rtxn)) = self.snapshot_txn(rtxn) else {
            return Ok(Vec::new());
        };

        let mut child_ids = Vec::new();
        child_ids.extend(
            rtxn.children(parent_id)?
                .collect::<anyhow::Result<Vec<_>>>()?,
        );

        let mut children = Vec::with_capacity(child_ids.len());
        for child_id in child_ids {
            if let Some(child) = rtxn.node(child_id)? {
                children.push(child);
            }
        }
        children.sort_by(compare_nodes_by_source);
        Ok(children)
    }

    fn function_signature(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node_id: NodeId,
    ) -> anyhow::Result<Option<FunctionSignature>> {
        let Some((_snap, rtxn)) = self.snapshot_txn(rtxn) else {
            return Ok(None);
        };
        rtxn.signature(node_id)
    }

    fn static_metadata(
        &self,
        rtxn: Option<&GraphReadTxn<'_>>,
        node_id: NodeId,
    ) -> anyhow::Result<Option<StaticMetadata>> {
        let Some((_snap, rtxn)) = self.snapshot_txn(rtxn) else {
            return Ok(None);
        };
        rtxn.static_metadata(node_id)
    }

    fn snapshot_txn<'txn, 'snapshot>(
        &self,
        rtxn: Option<&'txn GraphReadTxn<'snapshot>>,
    ) -> Option<(&'snap OpenedSnapshot, &'txn GraphReadTxn<'snapshot>)> {
        Some((self.snap?, rtxn?))
    }

    fn units_for_text(&self, unit_kind: EmbeddingUnitKind, text: String) -> Vec<EmbeddingInput> {
        if self.emit_split_units && unit_kind == EmbeddingUnitKind::Body {
            let parts = split_by_estimated_tokens(&text, self.max_len);
            if parts.len() > 1 {
                let split_total = parts.len().min(MAX_SPLIT_BODY_UNITS) as u16;
                return parts
                    .into_iter()
                    .take(MAX_SPLIT_BODY_UNITS)
                    .enumerate()
                    .map(|(index, part)| {
                        make_input(
                            EmbeddingUnitKind::SplitBody,
                            index as u16,
                            index as u16,
                            split_total,
                            false,
                            part,
                        )
                    })
                    .collect();
            }
        }

        vec![self.single_unit_for_text(unit_kind, EMBEDDING_UNIT_ORDINAL_V1, text)]
    }

    fn single_unit_for_text(
        &self,
        unit_kind: EmbeddingUnitKind,
        unit_ordinal: u16,
        text: String,
    ) -> EmbeddingInput {
        let raw_estimate = estimate_tokens(&text);
        let split_total = estimated_split_total(raw_estimate, self.max_len);
        let truncated = raw_estimate > self.max_len;
        let text = if truncated {
            truncate_to_estimated_tokens(&text, self.max_len)
        } else {
            text
        };
        make_input(unit_kind, unit_ordinal, 0, split_total, truncated, text)
    }
}

/// Compatibility wrapper for callers/tests that only have a node and a source
/// slice. Snapshot-aware cache preparation should use `EmbeddingRenderContext`.
pub fn embedding_inputs(node: &Node, source_slice: &str) -> Vec<EmbeddingInput> {
    EmbeddingRenderContext::detached(DETACHED_RENDER_MAX_LEN)
        .render_node(None, node, source_slice)
        .unwrap_or_default()
}

pub fn input_hash(input: &str) -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let full = hasher.finalize();
    let mut input_hash = [0u8; 16];
    input_hash.copy_from_slice(&full[..16]);
    input_hash
}

fn make_input(
    unit_kind: EmbeddingUnitKind,
    unit_ordinal: u16,
    split_part: u16,
    split_total: u16,
    truncated: bool,
    text: String,
) -> EmbeddingInput {
    let input_hash = input_hash(&text);
    EmbeddingInput {
        unit_kind,
        unit_ordinal,
        split_part,
        split_total,
        truncated,
        text,
        input_hash,
    }
}

#[cfg(test)]
#[path = "../tests/input_tests.rs"]
mod tests;
