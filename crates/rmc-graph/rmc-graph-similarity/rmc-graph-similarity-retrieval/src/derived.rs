//! Built-in derive output among similarity seeds.
//!
//! The frontend writes each trusted built-in `#[derive(...)]` as one checked impl header in its
//! own expansion source: `#[automatically_derived] impl ... for T {}`. The header has no
//! associated items. The derived methods exist as body-less member nodes of that header, whose
//! `file` is the expansion source (coverage-fixes step 2.4). So a member node whose stored
//! expansion source is one empty, automatically derived trait impl is built-in derive output.
//!
//! A hand-written impl and proc-macro output keep their members inside the impl, so they never
//! match. The rule reads the snapshot's stored source facts only, never names.
//!
//! Each compilation of a file writes its own expansion source, so the lib copy and the lib-test
//! copy of one derived member are two nodes that the source-anchor copy rule cannot join: a
//! derive header has no checked token projection. Their expansion origins name the same
//! physical call site (the derive input), so the name and that call site identify one item.

use std::collections::HashMap;

use rmc_graph_model::{ItemKind, Node, SourceFileId};
use rmc_graph_store::OpenedSnapshot;

/// The identity of one built-in derive member across compilations: its qualified name and the
/// physical source span of the derive input.
pub(crate) type DeriveCopyKey = (String, SourceFileId, u32, u32);

#[derive(Clone, Copy)]
enum ExpansionKind {
    NotDeriveHeader,
    /// A built-in derive header, with the physical call site of its derive input when the
    /// snapshot proves one.
    DeriveHeader(Option<(SourceFileId, u32, u32)>),
}

/// Classifies member nodes as built-in derive output, with one parse for each expansion source.
pub(crate) struct DeriveOutputIndex<'snap> {
    snap: &'snap OpenedSnapshot,
    workspace_hash: String,
    by_file: HashMap<String, ExpansionKind>,
}

impl<'snap> DeriveOutputIndex<'snap> {
    pub(crate) fn new(snap: &'snap OpenedSnapshot) -> Self {
        Self {
            snap,
            workspace_hash: snap.manifest().workspace_hash.clone(),
            by_file: HashMap::new(),
        }
    }

    /// True when `node` is a member that a built-in derive adds. A member whose source fact
    /// cannot be read stays a normal seed.
    pub(crate) fn is_builtin_derive_member(&mut self, node: &Node) -> bool {
        matches!(self.member_kind(node), ExpansionKind::DeriveHeader(_))
    }

    /// The cross-compilation identity of a built-in derive member. `None` for any other node, and
    /// for a derive member whose derive input is not a physical source span (a derive inside
    /// macro output): such copies stay apart.
    pub(crate) fn derive_copy_key(&mut self, node: &Node) -> Option<DeriveCopyKey> {
        match self.member_kind(node) {
            ExpansionKind::DeriveHeader(Some((file, start, end))) => {
                Some((node.qualified_name.clone(), file, start, end))
            }
            ExpansionKind::DeriveHeader(None) | ExpansionKind::NotDeriveHeader => None,
        }
    }

    fn member_kind(&mut self, node: &Node) -> ExpansionKind {
        if !matches!(
            node.item_kind,
            Some(
                ItemKind::Method
                    | ItemKind::AssocFunction
                    | ItemKind::AssocConst
                    | ItemKind::AssocType
            )
        ) {
            return ExpansionKind::NotDeriveHeader;
        }
        let Some(file) = node.file.as_deref() else {
            return ExpansionKind::NotDeriveHeader;
        };
        if let Some(known) = self.by_file.get(file) {
            return *known;
        }
        let kind = self.classify_expansion(file);
        self.by_file.insert(file.to_owned(), kind);
        kind
    }

    fn classify_expansion(&self, file: &str) -> ExpansionKind {
        let id = self.source_file_id(file);
        let Ok(Some(source)) = self.snap.source_file(id) else {
            return ExpansionKind::NotDeriveHeader;
        };
        if !source.is_virtual()
            || !source
                .virtual_text()
                .is_some_and(is_builtin_derive_header_text)
        {
            return ExpansionKind::NotDeriveHeader;
        }
        ExpansionKind::DeriveHeader(self.physical_call_site(id))
    }

    /// The call site of the one expansion whose output is `file`, when it is a span of a
    /// physical source file.
    fn physical_call_site(&self, file: SourceFileId) -> Option<(SourceFileId, u32, u32)> {
        let rtxn = self.snap.read_txn().ok()?;
        let mut sites = rtxn
            .expansion_origins_for_output(file)
            .ok()?
            .filter_map(Result::ok)
            .filter(|origin| origin.virtual_file == file)
            .map(|origin| origin.call_site);
        let site = sites.next()?;
        if sites.next().is_some() {
            return None;
        }
        let caller = self.snap.source_file(site.file).ok()??;
        (!caller.is_virtual()).then_some((site.file, site.start, site.end))
    }

    fn source_file_id(&self, file: &str) -> SourceFileId {
        SourceFileId::from_components(&[&self.workspace_hash, "source-file", file])
    }
}

/// True for the rendered header of a built-in derive: exactly one trait impl with the
/// `#[automatically_derived]` attribute and no associated items.
pub(crate) fn is_builtin_derive_header_text(text: &str) -> bool {
    let Ok(file) = syn::parse_file(text) else {
        return false;
    };
    let [syn::Item::Impl(item)] = file.items.as_slice() else {
        return false;
    };
    item.trait_.is_some()
        && item.items.is_empty()
        && item
            .attrs
            .iter()
            .any(|attribute| attribute.path().is_ident("automatically_derived"))
}
