//! Declaration completeness of the scope that a discover answer reads (missing-derive-types F1).
//!
//! The build drops a declaration that it cannot prove (an unproved attribute, an impl with no
//! parent, an unexpanded member macro) and records a Declarations gap for it. So a name that the
//! graph does not hold is proved absent only when every Declarations key of the searched scope is
//! `Complete`. A discover answer that says "absent" (`empty`), lists a scope, or counts a
//! workspace reads these keys here, and gives a `declarations_incomplete` diagnostic when they do
//! not prove it. A failed or refused read is never a proof.

use super::{DeclarationGapView, DiscoverDiagnostic, UnavailableFileView};
use crate::params::CrateTargetKind;
use rmc_graph_model::{Node, NodeId, NodeKind};
use rmc_graph_query::declaration_completeness::{
    DeclarationCompleteness, DeclarationGapRow, DeclarationScope, UnavailableDeclarations,
};
use rmc_graph_query::prelude::SnapshotDeclarationCompletenessExt;
use rmc_graph_query::semantic_facts::SemanticReadLimits;
use rmc_graph_similarity::{CodeRole, RoleFilter, RoleMap};
use rmc_graph_store::OpenedSnapshot;
use std::collections::{BTreeSet, HashMap};

/// The number of gaps that a `declarations_incomplete` diagnostic shows.
pub const DECLARATION_GAP_CAP: usize = 5;
/// The gap rows that a completeness read gives for each scope: the most that a read allows. (The
/// derive stopgap of slice 1 needed every gap; slice 4 removed it and kept the read the same.)
pub const DECLARATION_READ_ROWS: usize = 256;
/// The number of incomplete crates that an aggregate diagnostic names.
pub const INCOMPLETE_CRATE_CAP: usize = 10;
/// The number of files with no Declarations key that a diagnostic names.
pub const UNAVAILABLE_FILE_CAP: usize = 10;
/// The reason of a file with no Declarations key: the build gave no proof either way.
pub const NO_DECLARATIONS_KEY: &str = "no_declarations_key";

/// What a set of scopes proves about the declarations they hold.
#[derive(Debug, Clone, Default)]
pub struct DeclarationCheck {
    /// The indexes (into the checked scopes) of the scopes that are not proved complete.
    not_proved: Vec<usize>,
    /// `None` when every scope is complete; else `unknown` (the read failed), `incomplete`
    /// (a gap), or `unavailable` (a file with no key, and no gap).
    state: Option<&'static str>,
    gap_count: usize,
    macro_gap_count: usize,
    gaps: Vec<DeclarationGapView>,
    /// The (file, compilation) pairs with no key, from the totals of every scope.
    unavailable_file_compilations: usize,
    /// Every distinct path that the reads listed (not cut to the cap).
    unavailable_paths: BTreeSet<String>,
    /// True when a read listed fewer files than its total, so the distinct count is a lower bound.
    unavailable_unlisted: bool,
    /// The first files with no key, one entry for each path, up to [`UNAVAILABLE_FILE_CAP`].
    unavailable: Vec<UnavailableFileView>,
    truncated: bool,
    error: Option<String>,
    /// The state of the Bindings that a facade spelling needs (an exact miss), when they are
    /// not complete.
    bindings: Option<&'static str>,
}

impl DeclarationCheck {
    /// Add the Bindings state of the modules that could re-export the name: a check with
    /// complete declarations is still not a proof when these bindings are not complete.
    pub fn with_bindings(mut self, state: &'static str) -> Self {
        self.bindings = Some(state);
        if self.state.is_none() {
            self.state = Some(state);
        }
        self
    }

    /// Read the Declarations keys of every scope in one read of the snapshot.
    pub fn read(snap: &OpenedSnapshot, scopes: &[DeclarationScope]) -> Self {
        // The gap sample and the file list share the read limit: the most rows a read allows;
        // the sample and the file list are cut to their own caps.
        let limits = SemanticReadLimits {
            max_rows: DECLARATION_READ_ROWS,
            ..SemanticReadLimits::default()
        };
        match snap.declaration_completeness_each(scopes, limits) {
            Ok(results) => Self::from_results(results),
            Err(error) => Self::failed(scopes.len(), format!("{error:#}")),
        }
    }

    /// A check that could not run: every scope is unproved.
    pub fn failed(scopes: usize, error: String) -> Self {
        Self {
            not_proved: (0..scopes).collect(),
            state: Some("unknown"),
            error: Some(error),
            ..Self::default()
        }
    }

    /// The check of the completeness reads `results`, one for each scope.
    fn from_results(results: Vec<DeclarationCompleteness>) -> Self {
        let mut check = Self::default();
        let mut incomplete = false;
        // The first gaps of every scope; the sample is the first of all of them by file, span,
        // and reason, so it does not depend on the scope order or the stored gap ids.
        let mut sample: Vec<DeclarationGapRow> = Vec::new();
        for (index, result) in results.into_iter().enumerate() {
            match result {
                DeclarationCompleteness::Complete { .. } => {}
                DeclarationCompleteness::Incomplete {
                    gaps,
                    total_gaps,
                    unavailable,
                    total_unavailable,
                    truncated,
                } => {
                    incomplete = true;
                    check.not_proved.push(index);
                    check.gap_count += total_gaps;
                    check.add_unavailable(&unavailable, total_unavailable);
                    check.truncated |= truncated;
                    sample.extend(gaps);
                }
                DeclarationCompleteness::Unavailable {
                    files,
                    total_files,
                    truncated,
                } => {
                    check.not_proved.push(index);
                    check.add_unavailable(&files, total_files);
                    check.truncated |= truncated;
                }
            }
        }
        sample.sort();
        sample.dedup_by(|a, b| a.path == b.path && a.span == b.span && a.reason == b.reason);
        check.macro_gap_count = sample
            .iter()
            .filter(|gap| {
                rmc_tools_common::unresolved_gap_hint::is_macro_declaration_gap(&gap.reason)
            })
            .count();
        check.gaps = sample
            .into_iter()
            .take(DECLARATION_GAP_CAP)
            .map(gap_view)
            .collect();
        if !check.not_proved.is_empty() {
            check.state = Some(if incomplete {
                "incomplete"
            } else {
                "unavailable"
            });
        }
        check.truncated |= check.gaps.len() < check.gap_count;
        check.truncated |= check.unavailable.len() < check.unavailable_paths.len();
        check
    }

    /// The distinct files with no key. Exact when every read listed all its files; else a lower
    /// bound ([`Self::unavailable_files_lower_bound`]).
    pub fn unavailable_files(&self) -> usize {
        self.unavailable_paths.len()
    }

    /// True when a read did not list all its files, so [`Self::unavailable_files`] is a lower
    /// bound.
    pub fn unavailable_files_lower_bound(&self) -> bool {
        self.unavailable_unlisted
    }

    /// Name the files with no key: one entry for each path (a file can lack a key in several
    /// compilations), up to [`UNAVAILABLE_FILE_CAP`] paths. `total` is the count of files with no
    /// key in this scope; the read can list fewer.
    fn add_unavailable(&mut self, files: &[UnavailableDeclarations], total: usize) {
        self.unavailable_file_compilations += total;
        self.unavailable_unlisted |= files.len() < total;
        for file in files {
            self.unavailable_paths.insert(file.path.clone());
            if let Some(entry) = self
                .unavailable
                .iter_mut()
                .find(|entry| entry.file == file.path)
            {
                entry.compilations += 1;
            } else if self.unavailable.len() < UNAVAILABLE_FILE_CAP {
                self.unavailable.push(UnavailableFileView {
                    file: file.path.clone(),
                    reason: NO_DECLARATIONS_KEY,
                    compilations: 1,
                });
            }
        }
    }

    /// Only complete declarations prove that a name the scope does not hold is absent.
    pub fn proves_absence(&self) -> bool {
        self.state.is_none()
    }

    /// The indexes of the checked scopes that are not proved complete.
    pub fn not_proved(&self) -> &[usize] {
        &self.not_proved
    }

    /// The `declarations_incomplete` diagnostic, or `None` when every scope is complete.
    /// `advisory` keeps the status of a response that has results (a fuzzy hit).
    pub fn diagnostic(
        &self,
        mode: &'static str,
        scope: String,
        advisory: bool,
        incomplete_crates: Vec<String>,
        meaning: &str,
    ) -> Option<DiscoverDiagnostic> {
        let state = self.state?;
        let incomplete_crate_count = incomplete_crates.len();
        let mut crates = incomplete_crates;
        crates.truncate(INCOMPLETE_CRATE_CAP);
        let mut cause = match (state, self.error.as_deref()) {
            (_, Some(error)) => format!("the declaration completeness read failed ({error})"),
            _ if self.gap_count > 0 => format!(
                "the build dropped declarations that it could not prove ({} Declarations gaps)",
                self.gap_count
            ),
            _ if self.unavailable_file_compilations > 0 => {
                let files = self.unavailable_files().max(1);
                format!(
                    "{}{files} {} of the scope {} no Declarations key",
                    if self.unavailable_unlisted {
                        "at least "
                    } else {
                        ""
                    },
                    if files == 1 { "file" } else { "files" },
                    if files == 1 && !self.unavailable_unlisted {
                        "has"
                    } else {
                        "have"
                    },
                )
            }
            _ => "the declarations are complete".to_string(),
        };
        if let Some(bindings) = self.bindings {
            cause.push_str(&format!(
                ", and the bindings that could re-export the name are {bindings}"
            ));
        }
        // The one-line form (7.1.3): the counts and what they mean; `include_coverage: true`
        // lists the gaps, the files, and the crates.
        // On-point slice 6b: with gaps, `gap_count` and `scope` give the count and the scope, so
        // the line gives what they mean (and the state of the bindings, when not complete).
        let lean_message = match (self.error.as_deref(), self.gap_count) {
            (Some(_), _) => format!(
                "the declaration completeness read failed in {scope}: {meaning}; include_coverage=true lists them"
            ),
            (None, 0) => {
                format!("{cause} in {scope}: {meaning}; include_coverage=true lists them")
            }
            (None, _) => {
                let bindings = self
                    .bindings
                    .map(|bindings| {
                        format!("the bindings that could re-export the name are {bindings}; ")
                    })
                    .unwrap_or_default();
                let macro_hint = if self.macro_gap_count > 0 {
                    "; macro-generated declarations may be missing — verify with workspace(action=\"search\")"
                } else {
                    ""
                };
                format!("{bindings}{meaning}{macro_hint}; include_coverage=true lists them")
            }
        };
        Some(DiscoverDiagnostic::DeclarationsIncomplete {
            mode,
            message: format!("{mode}: in {scope}, {cause}; {meaning}"),
            lean_message,
            scope,
            state,
            gap_count: self.gap_count,
            gaps: self.gaps.clone(),
            unavailable_files: self.unavailable_files(),
            unavailable_file_compilations: (self.unavailable_file_compilations
                != self.unavailable_files())
            .then_some(self.unavailable_file_compilations),
            unavailable_files_lower_bound: self.unavailable_unlisted,
            unavailable: self.unavailable.clone(),
            truncated: self.truncated,
            incomplete_crates: crates,
            incomplete_crate_count,
            bindings: self.bindings,
            advisory,
        })
    }
}

/// The lines of the gap come later, with the lines of the whole response
/// (`response::json_result_with_lines`).
fn gap_view(gap: DeclarationGapRow) -> DeclarationGapView {
    let reason = match serde_json::to_value(&gap.reason) {
        Ok(serde_json::Value::String(label)) => label,
        _ => format!("{:?}", gap.reason),
    };
    let (byte_start, byte_end) = match gap.span {
        Some((start, end)) => (Some(start), Some(end)),
        None => (None, None),
    };
    DeclarationGapView {
        file: gap.path,
        byte_start,
        byte_end,
        reason,
    }
}

/// Every crate node (compilation) of the snapshot.
pub fn compilations(snap: &OpenedSnapshot) -> anyhow::Result<Vec<(NodeId, Node)>> {
    let rtxn = snap.read_txn()?;
    let mut crates = Vec::new();
    for row in rtxn.nodes()? {
        let (id, node) = row?;
        if node.kind == NodeKind::Crate {
            crates.push((id, node));
        }
    }
    Ok(crates)
}

/// One compilation (crate node) that a request reads, with the label that a diagnostic shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeCompilation {
    pub id: NodeId,
    /// The crate name: the qualified name of the compilation.
    pub name: String,
    /// `agent`, `agent (bin)`, or `agent (cfg(test) copy)`.
    pub label: String,
}

impl ScopeCompilation {
    /// One compilation, labeled by its crate name and its target kind.
    pub fn of(id: NodeId, node: &Node) -> Self {
        Self {
            id,
            name: node.qualified_name.clone(),
            label: crate_label(node),
        }
    }
}

/// The crate name, with the target kind when it is not a library: `it (test)`.
fn crate_label(node: &Node) -> String {
    match CrateTargetKind::from_graph_kind(node.crate_target_kind.as_deref()) {
        CrateTargetKind::Lib => node.qualified_name.clone(),
        kind => format!("{} ({kind})", node.qualified_name),
    }
}

/// The compilations that a request under the role filter `filter` reads, by label. The graph has
/// one compilation for each Cargo target and one more for its `cfg(test)` copy:
/// - a base compilation counts when the filter admits the role of its code: the `lib`, `bin`, and
///   build-script compilations always (production code, and code of unknown role); the
///   integration tests and the test-support libraries with `include_tests`; the examples and the
///   benches with `include_examples`;
/// - the `cfg(test)` copy of an admitted base counts only with `include_tests`: a copy adds only
///   test code to the code of its base.
///
/// Every discover mode that reads the declaration completeness of its scope selects from this
/// list, so the gaps of test code count only when the request asks for test code.
pub fn admitted_compilations(
    snap: &OpenedSnapshot,
    filter: RoleFilter,
) -> anyhow::Result<Vec<ScopeCompilation>> {
    let roles = RoleMap::for_snapshot(snap)?;
    let crates = compilations(snap)?;
    let by_id: HashMap<NodeId, &Node> = crates.iter().map(|(id, node)| (*id, node)).collect();
    let mut admitted = Vec::new();
    for (id, node) in &crates {
        let base = roles.base_compilation(*id);
        let role = roles
            .compilation(base)
            .map_or(CodeRole::Unknown, |compilation| compilation.role);
        if !filter.admits(role) || (*id != base && !filter.include_tests) {
            continue;
        }
        let base_label = crate_label(by_id.get(&base).copied().unwrap_or(node));
        let label = if *id == base {
            base_label
        } else {
            format!("{base_label} (cfg(test) copy)")
        };
        admitted.push(ScopeCompilation {
            id: *id,
            name: node.qualified_name.clone(),
            label,
        });
    }
    // Node ids hash the workspace path, so their order is not stable; the list is by label.
    admitted.sort_by(|a, b| a.label.cmp(&b.label).then(a.id.cmp(&b.id)));
    Ok(admitted)
}

/// The compilations of `admitted` whose nodes a request `scope` can match: exact crate-segment
/// matching on both `crate_name` and `module`, so a crate scope `locomotion` matches only
/// `locomotion` compilations and never sibling crates such as `locomotion_avian`.
pub fn compilations_for_request_scope<'a>(
    admitted: &'a [ScopeCompilation],
    crate_name: Option<&str>,
    module: Option<&str>,
) -> Vec<&'a ScopeCompilation> {
    admitted
        .iter()
        .filter(|compilation| {
            let name = compilation.name.as_str();
            let by_module = match module {
                Some(module) => module.split("::").next() == Some(name),
                None => true,
            };
            let by_crate = match crate_name {
                Some(crate_name) => crate_name.split("::").next() == Some(name),
                None => true,
            };
            by_module && by_crate
        })
        .collect()
}

/// What a miss means when the declarations of the scope are not complete.
pub const MISS_NOT_PROVED: &str =
    "the miss is not proved: a match can be in a declaration that the build dropped";

/// The `declarations_incomplete` diagnostic of the compilations `selected`, or `None` when their
/// declarations are complete. `incomplete_crates` names (with a cap) the selected compilations
/// that are not proved complete. No compilation to read proves nothing.
pub fn scope_declarations(
    snap: &OpenedSnapshot,
    selected: &[&ScopeCompilation],
    scope: String,
    mode: &'static str,
    advisory: bool,
    meaning: &str,
) -> Option<DiscoverDiagnostic> {
    let scopes = selected
        .iter()
        .map(|compilation| DeclarationScope::Compilation(compilation.id))
        .collect::<Vec<_>>();
    let check = if scopes.is_empty() {
        DeclarationCheck::failed(0, "no compilation matches the request scope".to_string())
    } else {
        DeclarationCheck::read(snap, &scopes)
    };
    let incomplete_crates = check
        .not_proved()
        .iter()
        .filter_map(|index| selected.get(*index))
        .map(|compilation| compilation.label.clone())
        .collect();
    check.diagnostic(mode, scope, advisory, incomplete_crates, meaning)
}

/// The `declarations_incomplete` diagnostic of a filter over one compilation (`by_signature`,
/// `by_attribute`), or `None` when its declarations are complete. A function or an item that the
/// build dropped (an attribute it could not prove) has no node, so the filter cannot match it:
/// the rows are true, but the list is complete only when the declarations of the compilation
/// are (F1). The diagnostic is not advisory: the status is `incomplete`, with or without rows.
pub fn compilation_declarations(
    snap: &OpenedSnapshot,
    crate_id: NodeId,
    crate_name: &str,
    mode: &'static str,
) -> Option<DiscoverDiagnostic> {
    let rtxn = snap.read_txn().ok();
    let node = rtxn.and_then(|rtxn| rtxn.node(crate_id).ok().flatten());
    let compilation = match node {
        Some(node) => ScopeCompilation::of(crate_id, &node),
        None => ScopeCompilation {
            id: crate_id,
            name: crate_name.to_string(),
            label: crate_name.to_string(),
        },
    };
    scope_declarations(
        snap,
        &[&compilation],
        format!("crate {crate_name}"),
        mode,
        false,
        "the rows are true, but the list can miss items that the build dropped",
    )
}

/// The `declarations_incomplete` diagnostic of a mode that reads the nodes or the sources of a
/// request scope: the compilations of `admitted` (see [`admitted_compilations`]) that the scope
/// can match (see [`compilations_for_request_scope`]), or all of them without a scope. `None`
/// when their declarations are complete. `advisory` keeps the status of a response with results
/// (a fuzzy lookup hit).
pub fn request_scope_declarations(
    snap: &OpenedSnapshot,
    admitted: &[ScopeCompilation],
    crate_name: Option<&str>,
    module: Option<&str>,
    mode: &'static str,
    advisory: bool,
    meaning: &str,
) -> Option<DiscoverDiagnostic> {
    let selected = compilations_for_request_scope(admitted, crate_name, module);
    let names = selected
        .iter()
        .map(|compilation| compilation.name.as_str())
        .collect::<Vec<_>>();
    let scope = compilations_label(&names, crate_name.is_none() && module.is_none());
    scope_declarations(snap, &selected, scope, mode, advisory, meaning)
}

/// Add the `declarations_incomplete` diagnostic of the request scope to a response of a mode
/// that reads its nodes or its sources (`similar_to`, `cluster`, the `structural` roles), over
/// the compilations that the role filter `filter` admits. A declaration that the build dropped
/// has no node and no embedding, and code that an unproved macro makes is in no source scan:
/// when the declarations of the scope are not complete, a miss is `incomplete`, and the rows
/// keep a non-advisory diagnostic (`rows_meaning`).
pub fn push_scope_declarations(
    response: &mut super::DiscoverResponse,
    snap: &OpenedSnapshot,
    crate_name: Option<&str>,
    module: Option<&str>,
    filter: RoleFilter,
    mode: &'static str,
    rows_meaning: &str,
) {
    let meaning = if response.candidates.is_empty() {
        MISS_NOT_PROVED
    } else {
        rows_meaning
    };
    let diagnostic = match admitted_compilations(snap, filter) {
        Ok(admitted) => {
            request_scope_declarations(snap, &admitted, crate_name, module, mode, false, meaning)
        }
        Err(error) => DeclarationCheck::failed(1, format!("{error:#}")).diagnostic(
            mode,
            crate_name.map_or_else(
                || "the workspace".to_string(),
                |name| format!("crate {name}"),
            ),
            false,
            Vec::new(),
            meaning,
        ),
    };
    response.diagnostics.extend(diagnostic);
}

/// A short label for a set of compilations: `crate domain`, `crate domain (2 compilations)`, or
/// `the workspace (45 compilations)`.
pub fn compilations_label(names: &[&str], workspace: bool) -> String {
    let mut distinct = names.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    if workspace {
        return format!("the workspace ({} compilations)", names.len());
    }
    let list = match distinct.as_slice() {
        [] => return "no compilation".to_string(),
        [one] => format!("crate {one}"),
        many if many.len() <= 3 => format!("crates {}", many.join(", ")),
        many => format!("{} crates", many.len()),
    };
    if names.len() > distinct.len() {
        format!("{list} ({} compilations)", names.len())
    } else {
        list
    }
}

#[cfg(test)]
#[path = "../tests/discover_declarations_tests.rs"]
mod tests;
