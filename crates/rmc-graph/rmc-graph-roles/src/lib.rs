//! Code roles of graph items: production code, test code, test-support code, examples and
//! benches, or unknown.
//!
//! The role is derived from facts that a published snapshot already holds; no snapshot field
//! stores it (`.plans/test-role-filter.md`, design 3.2–3.4):
//! - the `crate_target_kind` of each compilation, and the source file of its root module, which
//!   tells a `cfg(test)` copy of a target from an integration-test target;
//! - the compilation topology (`ExternCrateImport` bindings), which tells which libraries only
//!   test, example, or bench compilations reach;
//! - the `UnknownCfg` gaps, which tell an item that is missing from a base compilation because
//!   its activation is unknown;
//! - the copy key of each node (Frontend schema 43, on-point slice 3a), which joins the copies of
//!   one item in different compilations: a hand-written item by its source anchor, a derive
//!   output or another rendered expansion by the source span that produced it, a crate by its root
//!   module. The representative of a class follows the source-equivalence rule of qualified-name
//!   lookup (outside `test` compilations first);
//! - the dev-only features of each `lib` and `bin` unit (`cargo.dev_only_features`) and the `cfg`
//!   attributes of its modules and items, which tell code that only a dev-dependency feature
//!   keeps (`.plans/output-7-fixes.md`, step 5; [`dev_gates`]).
//!
//! One [`RoleMap`] is built for each published graph and kept in memory, keyed by the workspace
//! and the graph id.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rmc_graph_model::{
    BindingKind, CopyKey, ExpansionFactId, ExpansionOriginFact, Namespace, Node, NodeId, NodeKind,
    ResolutionGapKind, ResolutionScope, SemanticCapability, SourceFileFact, SourceFileId,
};
use rmc_graph_store::{OpenedSnapshot, is_synthetic_extern_prelude};
use serde::Serialize;

mod dev_gates;

/// The role of one item, module, or source span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeRole {
    /// Code of a `lib`, `bin`, or build-script compilation that is not in test mode.
    Production,
    /// Code that exists only in `cfg(test)` or test-mode compilations.
    Test,
    /// Code of a workspace library that only test, example, or bench compilations reach, and code
    /// of a `lib` or `bin` compilation that only a dev-dependency feature keeps.
    TestSupport,
    /// Code of `example` and `bench` targets.
    ExampleBench,
    /// No rule can decide. For example, the item is missing from its base compilation
    /// because the activation of a `cfg` there is unknown.
    Unknown,
}

impl CodeRole {
    pub fn label(self) -> &'static str {
        match self {
            Self::Production => "production",
            Self::Test => "test",
            Self::TestSupport => "test_support",
            Self::ExampleBench => "example_bench",
            Self::Unknown => "unknown",
        }
    }

    /// When the copies of one item have different roles, the copy with the higher rank decides:
    /// `TestSupport` > `Production` > `ExampleBench` > `Test`. `Unknown` decides only when no
    /// other copy can.
    pub fn precedence(self) -> u8 {
        match self {
            Self::TestSupport => 4,
            Self::Production => 3,
            Self::ExampleBench => 2,
            Self::Test => 1,
            Self::Unknown => 0,
        }
    }
}

/// Which roles a request admits. `Production` and `Unknown` are always admitted: hiding an
/// unknown role would hide a coverage gap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct RoleFilter {
    pub include_tests: bool,
    pub include_examples: bool,
}

impl RoleFilter {
    /// Production and unknown code only: the default of every search-type tool.
    pub const PRODUCTION: Self = Self {
        include_tests: false,
        include_examples: false,
    };
    /// Every role.
    pub const ALL: Self = Self {
        include_tests: true,
        include_examples: true,
    };

    pub fn admits(self, role: CodeRole) -> bool {
        match role {
            CodeRole::Production | CodeRole::Unknown => true,
            CodeRole::Test | CodeRole::TestSupport => self.include_tests,
            CodeRole::ExampleBench => self.include_examples,
        }
    }

    /// The filter of a request. `legacy_skip_tests` is the old `skip_test_chunks` parameter: it
    /// applies only when `include_tests` is absent, and it gives a diagnostic that names the new
    /// parameter.
    pub fn from_request(
        include_tests: Option<bool>,
        include_examples: Option<bool>,
        legacy_skip_tests: Option<bool>,
    ) -> (Self, Option<String>) {
        let diagnostic = legacy_skip_tests.map(|skip| {
            format!(
                "skip_test_chunks is deprecated; use include_tests (skip_test_chunks={skip} is read as include_tests={})",
                include_tests.unwrap_or(!skip)
            )
        });
        let filter = Self {
            include_tests: include_tests
                .or(legacy_skip_tests.map(|skip| !skip))
                .unwrap_or(false),
            include_examples: include_examples.unwrap_or(false),
        };
        (filter, diagnostic)
    }
}

/// How many items of the request scope a [`RoleFilter`] removed, by role. These counts are
/// separate from embedding work (`provider_usage`) and from global health numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct ExcludedByRole {
    pub test: usize,
    pub test_support: usize,
    pub example_bench: usize,
}

impl ExcludedByRole {
    pub fn record(&mut self, role: CodeRole) {
        match role {
            CodeRole::Test => self.test += 1,
            CodeRole::TestSupport => self.test_support += 1,
            CodeRole::ExampleBench => self.example_bench += 1,
            CodeRole::Production | CodeRole::Unknown => {}
        }
    }

    pub fn total(&self) -> usize {
        self.test + self.test_support + self.example_bench
    }

    /// No item was removed.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

/// The kind of one compilation (one crate node), as the role rules see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompilationKind {
    /// A `lib` compilation (any library kind, also `proc-macro`).
    Library,
    /// A `bin` or build-script compilation.
    Program,
    Example,
    Bench,
    /// The `cfg(test)` copy of a target: its rows join the rows of [`CompilationRole::base`].
    TestCopy,
    /// An integration-test target (`[[test]]`, `tests/*.rs`).
    TestTarget,
    Unknown,
}

impl CompilationKind {
    /// A compilation that rustc builds in test mode or with `cfg(test)`.
    pub fn is_test(self) -> bool {
        matches!(self, Self::TestCopy | Self::TestTarget)
    }
}

/// The role facts of one compilation, for workspace aggregates that report one row for each
/// crate: a target and its `cfg(test)` copy are one crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompilationRole {
    pub kind: CompilationKind,
    /// The compilation whose row this one joins: the base compilation of a `cfg(test)` copy, else
    /// the compilation itself.
    pub base: NodeId,
    /// The role of the code that only this compilation holds: `Production` for a `lib` or `bin`
    /// (`TestSupport` for a declared support library), `Test` for a `cfg(test)` copy or an
    /// integration test, `ExampleBench` for an example, a bench, and their copies, `Unknown`
    /// otherwise.
    pub role: CodeRole,
    /// The workspace-relative package directory of the target root (`""` for the workspace
    /// root), when the root follows the Cargo target layout.
    pub package_dir: Option<String>,
}

/// The class of one compilation (one crate node).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrateClass {
    /// A `lib` compilation (any library kind, also `proc-macro`).
    Library,
    /// A `bin` or build-script compilation.
    Program,
    Example,
    Bench,
    /// The `cfg(test)` copy of the target whose base compilation is the given crate.
    TestCopy(NodeId),
    /// An integration-test target (`[[test]]`, `tests/*.rs`).
    TestTarget,
    Unknown,
}

impl CrateClass {
    fn is_test(self) -> bool {
        matches!(self, Self::TestCopy(_) | Self::TestTarget)
    }

    /// A consumer that is not production code: tests, examples, and benches.
    fn is_non_production_consumer(self) -> bool {
        matches!(
            self,
            Self::TestCopy(_) | Self::TestTarget | Self::Example | Self::Bench
        )
    }

    fn kind(self) -> CompilationKind {
        match self {
            Self::Library => CompilationKind::Library,
            Self::Program => CompilationKind::Program,
            Self::Example => CompilationKind::Example,
            Self::Bench => CompilationKind::Bench,
            Self::TestCopy(_) => CompilationKind::TestCopy,
            Self::TestTarget => CompilationKind::TestTarget,
            Self::Unknown => CompilationKind::Unknown,
        }
    }
}

/// Where one reference site is, without the compilation: the copy class of the innermost item or
/// module that holds it and the span relative to that item's start, or the file and the span when
/// no item or module holds it. The copies of one site (a call in a library function and the same
/// call in its `cfg(test)` copy, also inside a rendered expansion of each compilation) have one
/// key (on-point slice 3a).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SiteKey {
    Contained {
        container: NodeId,
        start: u32,
        end: u32,
    },
    Loose {
        file: String,
        start: u32,
        end: u32,
    },
}

/// Root physical provenance and compilation-free key of a virtual macro/derive expansion file
/// (`__rmc_expansion/<id>.rs`).
#[derive(Debug, Clone)]
struct VirtualFileOrigin {
    root_file: String,
    root_span: (u32, u32),
    canonical_file_key: String,
}

/// The derived roles of one published snapshot.
#[derive(Debug, Default)]
pub struct RoleMap {
    /// The role of each item and module node.
    roles: HashMap<NodeId, CodeRole>,
    /// The compilation (`crate_id`) of each node that belongs to a crate.
    node_crates: HashMap<NodeId, NodeId>,
    /// The representative copy of each item and module node (itself when it has no copy).
    representatives: HashMap<NodeId, NodeId>,
    /// The members of each copy class of items and modules that has more than one, by
    /// representative, in ascending id order.
    classes: HashMap<NodeId, Vec<NodeId>>,
    /// The representative copy of each crate node: a crate and its `cfg(test)` copy are one class
    /// (the copy that is not a `test` compilation represents it).
    crate_representatives: HashMap<NodeId, NodeId>,
    /// The members of each crate class that has more than one, by representative.
    crate_classes: HashMap<NodeId, Vec<NodeId>>,
    /// Item and module nodes declared in a file: `(start, end, node)`.
    file_nodes: HashMap<String, Vec<(u32, u32, NodeId)>>,
    /// Module nodes whose contents are a file.
    file_modules: HashMap<String, Vec<NodeId>>,
    /// Files that at least one compilation contains.
    compiled_files: BTreeSet<String>,
    /// Root physical provenance of virtual expansion files (`__rmc_expansion/<id>.rs`), so
    /// generated sites outside any generated item (such as `impl Trait for Type` headers) collapse
    /// across `lib` and `cfg(test)` compilations and inherit the role of their macro call site.
    virtual_origins: HashMap<String, VirtualFileOrigin>,
    /// Virtual expansion files grouped by their compilation-free `canonical_file_key`, so
    /// [`CfgGaps`] can inspect `UnknownCfg` gaps recorded on sibling compilations' rendered
    /// expansions of the same macro call.
    virtual_siblings: HashMap<String, Vec<String>>,
    /// The role facts of each compilation (crate node).
    compilations: HashMap<NodeId, CompilationRole>,
}

const ROLE_MAP_CACHE_CAPACITY: usize = 8;
const MAX_ANCESTOR_STEPS: usize = 64;

type RoleMapKey = (PathBuf, String);

static ROLE_MAP_CACHE: Mutex<Vec<(RoleMapKey, Arc<RoleMap>)>> = Mutex::new(Vec::new());

/// The role of `node` in `snap`.
pub fn role_of_node(snap: &OpenedSnapshot, node: NodeId) -> Result<CodeRole> {
    Ok(RoleMap::for_snapshot(snap)?.role_of_node(node))
}

/// The role of the source span `span` of the workspace-relative `file` in `snap`.
pub fn role_of_span(snap: &OpenedSnapshot, file: &str, span: (u32, u32)) -> Result<CodeRole> {
    Ok(RoleMap::for_snapshot(snap)?.role_of_span(file, span))
}

impl RoleMap {
    /// The role map of `snap`, built once for each workspace and graph id.
    pub fn for_snapshot(snap: &OpenedSnapshot) -> Result<Arc<Self>> {
        let key = (
            snap.workspace_root().to_path_buf(),
            snap.graph_id().to_owned(),
        );
        {
            let cache = ROLE_MAP_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((_, map)) = cache.iter().find(|(cached, _)| *cached == key) {
                return Ok(Arc::clone(map));
            }
        }
        let map = Arc::new(Self::build(snap)?);
        let mut cache = ROLE_MAP_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.retain(|(cached, _)| *cached != key);
        if cache.len() >= ROLE_MAP_CACHE_CAPACITY {
            cache.remove(0);
        }
        cache.push((key, Arc::clone(&map)));
        Ok(map)
    }

    /// Build the role map of `snap` with one pass over its nodes, bindings, and source files.
    pub fn build(snap: &OpenedSnapshot) -> Result<Self> {
        let rtxn = snap.read_txn()?;
        let nodes = rtxn.nodes()?.collect::<Result<BTreeMap<NodeId, Node>>>()?;

        let classes = classify_crates(&nodes);
        let dependents = compilation_dependents(&rtxn, &nodes)?;
        let package_dirs = package_dirs(&nodes, &classes);
        let test_support = test_support_libraries(&nodes, &classes, &dependents, &package_dirs);
        let copy_roles: HashMap<NodeId, CodeRole> = classes
            .iter()
            .map(|(id, class)| {
                let role = match class {
                    CrateClass::Library if test_support.contains(id) => CodeRole::TestSupport,
                    CrateClass::Library | CrateClass::Program => CodeRole::Production,
                    CrateClass::Example | CrateClass::Bench => CodeRole::ExampleBench,
                    CrateClass::TestCopy(base) => match classes.get(base) {
                        Some(CrateClass::Example | CrateClass::Bench) => CodeRole::ExampleBench,
                        _ => CodeRole::Test,
                    },
                    CrateClass::TestTarget => CodeRole::Test,
                    CrateClass::Unknown => CodeRole::Unknown,
                };
                (*id, role)
            })
            .collect();

        let mut source_file_ids = HashMap::new();
        let mut source_files = HashMap::new();
        let mut compiled_files = BTreeSet::new();
        for row in rtxn.source_files()? {
            let (id, fact) = row?;
            if !fact.contexts.is_empty() {
                compiled_files.insert(fact.path.clone());
            }
            source_file_ids.insert(fact.path.clone(), id);
            source_files.insert(id, fact);
        }
        let mut virtual_origins = HashMap::new();
        let mut virtual_siblings: HashMap<String, Vec<String>> = HashMap::new();
        if source_files.values().any(SourceFileFact::is_virtual) {
            let mut origins: HashMap<ExpansionFactId, ExpansionOriginFact> = HashMap::new();
            for row in rtxn.expansion_origins()? {
                let origin = row?;
                origins.insert(origin.id, origin);
            }
            for fact in source_files.values().filter(|fact| fact.is_virtual()) {
                if let Some(origin) = resolve_virtual_origin(fact, &source_files, &origins) {
                    virtual_siblings
                        .entry(origin.canonical_file_key.clone())
                        .or_default()
                        .push(fact.path.clone());
                    virtual_origins.insert(fact.path.clone(), origin);
                }
            }
        }
        for siblings in virtual_siblings.values_mut() {
            siblings.sort();
        }

        let compilations = classes
            .iter()
            .map(|(id, class)| {
                let base = match class {
                    CrateClass::TestCopy(base) => *base,
                    _ => *id,
                };
                let compilation = CompilationRole {
                    kind: class.kind(),
                    base,
                    role: copy_roles.get(id).copied().unwrap_or(CodeRole::Unknown),
                    package_dir: package_dirs.get(id).cloned().flatten(),
                };
                (*id, compilation)
            })
            .collect();
        let mut map = Self {
            compiled_files,
            virtual_origins,
            virtual_siblings,
            compilations,
            ..Self::default()
        };
        let workspace_hash = rmc_graph_model::workspace_hash(snap.workspace_root());
        let gated = dev_gates::dev_gated_nodes(&rtxn, &nodes, &classes, &workspace_hash)?;
        let mut unknown_gaps = UnknownCfgGaps::new(snap, &classes, &source_file_ids, &nodes);
        for members in equivalence_classes(snap, &rtxn, &nodes)? {
            let (representative, members) = members;
            // A copy that only a dev-only feature keeps is test-support code; the other copies
            // decide as before, and a production copy outside the gate keeps the production role.
            let mut role = members
                .iter()
                .filter(|id| !gated.contains(id))
                .map(|id| {
                    nodes
                        .get(id)
                        .and_then(|node| node.crate_id)
                        .and_then(|krate| copy_roles.get(&krate).copied())
                        .unwrap_or(CodeRole::Unknown)
                })
                .max_by_key(|role| role.precedence())
                .unwrap_or(CodeRole::Unknown);
            if role == CodeRole::Test
                && members
                    .iter()
                    .any(|id| unknown_gaps.covers_node_or_ancestor(&nodes, *id))
            {
                role = CodeRole::Unknown;
            }
            if role != CodeRole::Production && members.iter().any(|id| gated.contains(id)) {
                role = CodeRole::TestSupport;
            }
            for id in &members {
                map.roles.insert(*id, role);
                map.representatives.insert(*id, representative);
            }
            if members.len() > 1 {
                let mut members = members;
                members.sort();
                map.classes.insert(representative, members);
            }
        }
        for (representative, members) in crate_copy_classes(&rtxn, &nodes)? {
            for id in &members {
                map.crate_representatives.insert(*id, representative);
            }
            if members.len() > 1 {
                map.crate_classes.insert(representative, members);
            }
        }

        for (id, node) in &nodes {
            if let Some(crate_id) = node.crate_id {
                map.node_crates.insert(*id, crate_id);
            }
            if !matches!(node.kind, NodeKind::Item | NodeKind::Module) {
                continue;
            }
            if let (Some(file), Some((start, end))) = (node.file.as_ref(), node.span) {
                map.file_nodes
                    .entry(file.clone())
                    .or_default()
                    .push((start, end, *id));
            }
            if node.kind == NodeKind::Module {
                if let Some(contents) = node.module_source_file.as_ref() {
                    map.file_modules
                        .entry(contents.clone())
                        .or_default()
                        .push(*id);
                }
            }
        }
        Ok(map)
    }

    /// The role of an item or module node. `Unknown` for a node that is neither, or that the
    /// snapshot does not hold.
    pub fn role_of_node(&self, node: NodeId) -> CodeRole {
        self.roles.get(&node).copied().unwrap_or(CodeRole::Unknown)
    }

    /// The compilation (`crate_id`) that owns `node`, when `node` belongs to a crate of the
    /// snapshot.
    pub fn crate_of_node(&self, node: NodeId) -> Option<NodeId> {
        self.node_crates.get(&node).copied()
    }

    /// The root physical macro/derive call site `(root_file, root_span)` of a virtual expansion
    /// file (`__rmc_expansion/<id>.rs`), or `None` for a physical file.
    pub fn virtual_origin(&self, file: &str) -> Option<(&str, (u32, u32))> {
        self.virtual_origins
            .get(file)
            .map(|origin| (origin.root_file.as_str(), origin.root_span))
    }

    /// The representative copy of an item or module: the copy that search and overlap results
    /// show for all copies of one source declaration. The node itself when it has no copy.
    pub fn representative(&self, node: NodeId) -> NodeId {
        self.representatives.get(&node).copied().unwrap_or(node)
    }

    /// The copies of an item or module (the same source item in each compilation that holds it,
    /// by the Frontend copy key), or of a crate (a crate and its `cfg(test)` copy), in ascending id
    /// order and `node` included. The node alone when it has no copy.
    pub fn copies_of(&self, node: NodeId) -> Vec<NodeId> {
        let class = match self.crate_representatives.get(&node) {
            Some(representative) => self.crate_classes.get(representative),
            None => self.classes.get(&self.representative(node)),
        };
        class.cloned().unwrap_or_else(|| vec![node])
    }

    /// The representative copy of a crate node: the compilation that is not a `test` copy (a
    /// library before a binary), else the lowest id. The node itself when it has no copy or is no
    /// crate of the snapshot.
    pub fn crate_representative(&self, crate_id: NodeId) -> NodeId {
        self.crate_representatives
            .get(&crate_id)
            .copied()
            .unwrap_or(crate_id)
    }

    /// The key of the reference site `span` of `file`, the same for every copy of the site
    /// ([`SiteKey`]).
    pub fn site_key(&self, file: &str, span: (u32, u32)) -> SiteKey {
        match self.innermost(file, span) {
            Some((start, node)) => SiteKey::Contained {
                container: self.representative(node),
                start: span.0.saturating_sub(start),
                end: span.1.saturating_sub(start),
            },
            None => SiteKey::Loose {
                file: self.virtual_origins.get(file).map_or_else(
                    || file.to_owned(),
                    |origin| origin.canonical_file_key.clone(),
                ),
                start: span.0,
                end: span.1,
            },
        }
    }

    /// The innermost item or module that contains `span` in `file`: its start and its id. Among
    /// copies with one span, the lowest id (they share one representative).
    fn innermost(&self, file: &str, span: (u32, u32)) -> Option<(u32, NodeId)> {
        self.file_nodes
            .get(file)
            .into_iter()
            .flatten()
            .filter(|(start, end, _)| *start <= span.0 && span.1 <= *end)
            .min_by_key(|(start, end, id)| (end - start, *id))
            .map(|(start, _, id)| (*start, *id))
    }

    /// The role of the innermost item or module that contains `span` in `file`. When no item
    /// contains it, the role of the module whose contents are `file` (or, for a virtual expansion
    /// file, the role of its root macro call site). `Unknown` when no compilation contains `file`.
    pub fn role_of_span(&self, file: &str, span: (u32, u32)) -> CodeRole {
        if !self.compiled_files.contains(file) {
            return CodeRole::Unknown;
        }
        if let Some((_, node)) = self.innermost(file, span) {
            return self.role_of_node(node);
        }
        if let Some(origin) = self.virtual_origins.get(file) {
            return self.role_of_span(&origin.root_file, origin.root_span);
        }
        self.role_of_file(file)
    }

    /// The role of the module whose contents are `file`: the role of a row that has a file but
    /// no usable span. `Unknown` when no compilation contains `file`.
    pub fn role_of_file(&self, file: &str) -> CodeRole {
        if !self.compiled_files.contains(file) {
            return CodeRole::Unknown;
        }
        if let Some(origin) = self.virtual_origins.get(file) {
            return self.role_of_span(&origin.root_file, origin.root_span);
        }
        self.file_modules
            .get(file)
            .into_iter()
            .flatten()
            .map(|module| self.role_of_node(*module))
            .max_by_key(|role| role.precedence())
            .unwrap_or(CodeRole::Unknown)
    }

    /// The role facts of the compilation `crate_id` (a crate node). `None` for a node that is not
    /// a crate of the snapshot.
    pub fn compilation(&self, crate_id: NodeId) -> Option<&CompilationRole> {
        self.compilations.get(&crate_id)
    }

    /// The compilation whose row `crate_id` joins: the base of a `cfg(test)` copy, else itself.
    pub fn base_compilation(&self, crate_id: NodeId) -> NodeId {
        self.compilation(crate_id)
            .map_or(crate_id, |compilation| compilation.base)
    }

    /// The role of one reference site (a usage or an import) that the compilations `copies`
    /// hold, inside code whose role is `container` (the item or module that holds the site).
    ///
    /// The compilations decide first, with the item precedence. A copy in a compilation outside
    /// test mode proves the site there: production code (test-support code in a support
    /// library, and in a container that only a dev-only feature keeps, which has the role
    /// `TestSupport`). A site of an integration test, an example, or a bench has the role of its whole
    /// target. Only a site that a `cfg(test)` copy of a production target holds, and no
    /// production compilation, needs the container: it is test code in a `cfg(test)` region, but
    /// its `cfg` may also be unknown outside test mode. So it is `Unknown` when the container is
    /// unknown, and when the container is not test code and `unknown_cfg()` says that a
    /// compilation outside test mode records an unknown `cfg` there (no guess, as for items).
    /// A site with no copy, or with a copy in a compilation of unknown kind and no production
    /// copy, is `Unknown`.
    pub fn site_role(
        &self,
        container: CodeRole,
        copies: impl IntoIterator<Item = NodeId>,
        unknown_cfg: impl FnOnce() -> bool,
    ) -> CodeRole {
        let facts: Vec<(CompilationKind, CodeRole)> = copies
            .into_iter()
            .map(|krate| {
                self.compilation(krate).map_or(
                    (CompilationKind::Unknown, CodeRole::Unknown),
                    |compilation| (compilation.kind, compilation.role),
                )
            })
            .collect();
        let copy = facts
            .iter()
            .map(|(_, role)| *role)
            .max_by_key(|role| role.precedence())
            .unwrap_or(CodeRole::Unknown);
        // Inside code that only a dev-only feature keeps, a production compilation holds the site
        // only through that feature.
        if copy == CodeRole::Production && container == CodeRole::TestSupport {
            return CodeRole::TestSupport;
        }
        if matches!(copy, CodeRole::Production | CodeRole::TestSupport) {
            return copy;
        }
        if facts.is_empty() || facts.iter().any(|(_, role)| *role == CodeRole::Unknown) {
            return CodeRole::Unknown;
        }
        let in_test_copy = facts
            .iter()
            .any(|(kind, role)| *kind == CompilationKind::TestCopy && *role == CodeRole::Test);
        if !in_test_copy {
            return copy;
        }
        if container == CodeRole::Unknown || (container != CodeRole::Test && unknown_cfg()) {
            return CodeRole::Unknown;
        }
        copy
    }

    /// Collect deduplicated cross-crate usage, import, and manifest-prelude sites satisfying
    /// `keep_site`, with each site's resolved [`CodeRole`]. Shared by `workspace_overview`,
    /// `crate_metrics`, and `map_pane` so crate coupling stays identical across `discover` and
    /// `observe`.
    pub fn cross_crate_sites(
        &self,
        snap: &OpenedSnapshot,
        nodes: &BTreeMap<NodeId, Node>,
        mut keep_site: impl FnMut(NodeId, NodeId, NodeId, NodeId) -> bool,
    ) -> Result<Vec<CrossCrateSite>> {
        type UsageKey = (NodeId, NodeId, NodeId, String, u32, u32);
        type ImportKey = (
            NodeId,
            NodeId,
            NodeId,
            NodeId,
            Namespace,
            String,
            BindingKind,
        );
        type PreludeKey = (NodeId, NodeId, NodeId, NodeId);

        let rtxn = snap.read_txn()?;
        let mut gaps = CfgGaps::new(snap, self)?;
        let mut edge_pair = |from: NodeId, to: NodeId| -> Option<(NodeId, NodeId, NodeId)> {
            let compilation = nodes.get(&from)?.crate_id?;
            let consumer = self.base_compilation(compilation);
            let producer = self.base_compilation(nodes.get(&to)?.crate_id?);
            (consumer != producer && keep_site(consumer, from, producer, to)).then_some((
                consumer,
                producer,
                compilation,
            ))
        };

        let mut usages: HashMap<UsageKey, BTreeSet<NodeId>> = HashMap::new();
        for row in rtxn.usages()? {
            let (_, usage) = row?;
            let Some((consumer, producer, comp)) = edge_pair(usage.consumer_module, usage.target)
            else {
                continue;
            };
            usages
                .entry((
                    consumer,
                    producer,
                    self.representative(usage.target),
                    usage.file,
                    usage.start,
                    usage.end,
                ))
                .or_default()
                .insert(comp);
        }

        let mut imports: HashMap<ImportKey, (BTreeSet<NodeId>, NodeId)> = HashMap::new();
        let mut preludes: HashMap<PreludeKey, BTreeSet<NodeId>> = HashMap::new();
        for row in rtxn.bindings()? {
            let (binding_id, binding) = row?;
            if binding.kind == BindingKind::Declared {
                continue;
            }
            let Some((consumer, producer, comp)) = edge_pair(binding.from_module, binding.target)
            else {
                continue;
            };
            let from_parent = nodes.get(&binding.from_module).and_then(|n| n.parent_id);
            if is_synthetic_extern_prelude(&rtxn, binding_id, &binding, from_parent)? {
                preludes
                    .entry((
                        consumer,
                        producer,
                        self.representative(binding.target),
                        self.representative(binding.from_module),
                    ))
                    .or_default()
                    .insert(comp);
                continue;
            }
            let key = (
                consumer,
                producer,
                self.representative(binding.target),
                self.representative(binding.from_module),
                binding.namespace,
                binding.visible_name,
                binding.kind,
            );
            imports
                .entry(key)
                .or_insert_with(|| (BTreeSet::new(), binding.from_module))
                .0
                .insert(comp);
        }

        let mut sites = Vec::with_capacity(usages.len() + imports.len() + preludes.len());
        for ((consumer, producer, target, file, start, end), copies) in usages {
            let container = self.role_of_span(&file, (start, end));
            let role = self.site_role(container, copies, || gaps.covers(&file, Some((start, end))));
            sites.push(CrossCrateSite {
                consumer,
                producer,
                target,
                kind: CrossCrateSiteKind::Usage,
                role,
            });
        }
        for ((consumer, producer, target, module, _, _, kind), (copies, module_copy)) in imports {
            let container = self.role_of_node(module);
            let role = self.site_role(container, copies, || {
                import_cfg_unknown(nodes, module_copy, &mut gaps)
            });
            sites.push(CrossCrateSite {
                consumer,
                producer,
                target,
                kind: CrossCrateSiteKind::Import(kind),
                role,
            });
        }
        for ((consumer, producer, target, module), copies) in preludes {
            let container = self.role_of_node(module);
            let role = self.site_role(container, copies, || false);
            sites.push(CrossCrateSite {
                consumer,
                producer,
                target,
                kind: CrossCrateSiteKind::ManifestPrelude,
                role,
            });
        }
        Ok(sites)
    }
}

/// How a cross-crate site connects its consumer and producer crates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossCrateSiteKind {
    /// A non-import reference site (call, type path, const/static, pattern).
    Usage,
    /// A source-written import binding (`use`, glob, or explicit `extern crate`).
    Import(BindingKind),
    /// A synthetic Cargo extern-prelude binding seeded into a crate root from
    /// `Cargo.toml` dependencies (no source reference site).
    ManifestPrelude,
}

/// One deduplicated cross-crate usage, import, or manifest-prelude site with its base crate
/// endpoints and role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrossCrateSite {
    pub consumer: NodeId,
    pub producer: NodeId,
    pub target: NodeId,
    pub kind: CrossCrateSiteKind,
    pub role: CodeRole,
}

fn import_cfg_unknown(
    nodes: &BTreeMap<NodeId, Node>,
    module: NodeId,
    gaps: &mut CfgGaps<'_>,
) -> bool {
    let Some(node) = nodes.get(&module) else {
        return true;
    };
    let Some(contents) = node.module_source_file.as_ref().or(node.file.as_ref()) else {
        return true;
    };
    let inline = node.file.as_ref() == Some(contents);
    gaps.covers(contents, if inline { node.span } else { None })
}

/// The `cfg` gaps that compilations outside test mode record (`UnknownCfg` gaps of any
/// capability; a feature alternative records the same kind), read once for each file. A reference
/// site inside such a gap may exist in that compilation, so [`RoleMap::site_role`] does not call it
/// test code when only test compilations hold it.
pub struct CfgGaps<'a> {
    snap: &'a OpenedSnapshot,
    roles: &'a RoleMap,
    file_ids: HashMap<String, SourceFileId>,
    by_file: HashMap<String, Vec<(u32, u32)>>,
    macro_gaps_by_file: HashMap<String, Vec<(u32, u32)>>,
}

impl<'a> CfgGaps<'a> {
    pub fn new(snap: &'a OpenedSnapshot, roles: &'a RoleMap) -> Result<Self> {
        let rtxn = snap.read_txn()?;
        let mut file_ids = HashMap::new();
        for row in rtxn.source_files()? {
            let (id, fact) = row?;
            file_ids.insert(fact.path, id);
        }
        Ok(Self {
            snap,
            roles,
            file_ids,
            by_file: HashMap::new(),
            macro_gaps_by_file: HashMap::new(),
        })
    }

    /// Whether such a gap overlaps `span` of the workspace-relative `file`, or, with no span, is
    /// anywhere in `file`. For a virtual expansion file (`__rmc_expansion/<id>.rs`), this also
    /// checks whether any sibling compilation's rendered expansion of the same macro call recorded
    /// a non-test `UnknownCfg` gap and whether a non-test `UnknownCfg` or `GeneratedMacro` gap
    /// overlaps the root physical macro call site, so unknown-`cfg` generated sites stay
    /// `CodeRole::Unknown`.
    pub fn covers(&mut self, file: &str, span: Option<(u32, u32)>) -> bool {
        if self.covers_direct(file, span) {
            return true;
        }
        if let Some(origin) = self.roles.virtual_origins.get(file) {
            if self.covers_direct(file, None) {
                return true;
            }
            if let Some(siblings) = self.roles.virtual_siblings.get(&origin.canonical_file_key) {
                for sibling in siblings {
                    if sibling != file && self.covers_direct(sibling, None) {
                        return true;
                    }
                }
            }
            if self.covers_macro_call(&origin.root_file, origin.root_span) {
                return true;
            }
        }
        false
    }

    fn covers_direct(&mut self, file: &str, span: Option<(u32, u32)>) -> bool {
        if !self.by_file.contains_key(file) {
            let gaps = self.read(file, false);
            self.by_file.insert(file.to_owned(), gaps);
        }
        self.by_file[file].iter().any(|(start, end)| match span {
            Some((site_start, site_end)) => *start <= site_end && site_start <= *end,
            None => true,
        })
    }

    fn covers_macro_call(&mut self, file: &str, span: (u32, u32)) -> bool {
        if !self.macro_gaps_by_file.contains_key(file) {
            let gaps = self.read(file, true);
            self.macro_gaps_by_file.insert(file.to_owned(), gaps);
        }
        self.macro_gaps_by_file[file]
            .iter()
            .any(|(start, end)| *start <= span.1 && span.0 <= *end)
    }

    fn read(&self, file: &str, include_generated_macro: bool) -> Vec<(u32, u32)> {
        let Some(file_id) = self.file_ids.get(file) else {
            return Vec::new();
        };
        // A gap index that cannot be read cannot prove that a compilation lacks the site: the
        // whole file counts as covered, so its test-only sites become `Unknown`.
        let Ok(gaps) = self.snap.resolution_gaps_for_source_file(*file_id) else {
            return vec![(0, u32::MAX)];
        };
        gaps.into_iter()
            .filter(|gap| {
                gap.reason == ResolutionGapKind::UnknownCfg
                    || (include_generated_macro && gap.reason == ResolutionGapKind::GeneratedMacro)
            })
            .filter(|gap| match &gap.scope {
                ResolutionScope::SourceFile { compilation, .. }
                | ResolutionScope::Compilation(compilation) => !self
                    .roles
                    .compilation(*compilation)
                    .is_some_and(|compilation| compilation.kind.is_test()),
                // No compilation to tell test mode apart: the gap counts.
                ResolutionScope::Workspace(_) | ResolutionScope::SemanticNode(_) => true,
            })
            .map(|gap| gap.span.unwrap_or((0, u32::MAX)))
            .collect()
    }
}

/// The role of the one-based, inclusive line range `lines` of the workspace-relative `file`: a
/// BM25 chunk or a literal match that maps to no search item. The lines become a byte span through
/// the snapshot's sealed line table, and the span gets [`RoleMap::role_of_span`]. A file with no
/// sealed line table (for example a file that changed after the snapshot) gets
/// [`RoleMap::role_of_file`]: its live offsets are never used.
pub fn role_of_lines(
    snap: &OpenedSnapshot,
    roles: &RoleMap,
    file: &str,
    lines: (u32, u32),
) -> CodeRole {
    let Ok(table) = snap.line_to_byte(file) else {
        return roles.role_of_file(file);
    };
    let line_start = |line: u32| -> Option<u32> {
        line.checked_sub(1)
            .and_then(|index| table.get(index as usize).copied())
    };
    let Some(start) = line_start(lines.0) else {
        return roles.role_of_file(file);
    };
    let end = line_start(lines.1.saturating_add(1))
        .map(|next| next.saturating_sub(1).max(start))
        .unwrap_or(start);
    roles.role_of_span(file, (start, end))
}

/// The largest BM25 window that a role-filtered request reads.
///
/// A window holds one row for each chunk, and each row is mapped to a graph item before the role
/// filter. 1,000 rows keep one request below about a second of mapping work and a few MB of chunk
/// text, also in a workspace where test code fills most of the top hits. It is also the bound of
/// the exact-literal scan, so both index-backed and literal results stop at the same size.
pub const BM25_WINDOW_MAX: usize = 1_000;

/// How an adaptive BM25 window ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct OverFetch {
    /// The size of the last window that was read.
    pub window: usize,
    /// The index had fewer rows than the window: every match was read.
    pub exhausted: bool,
    /// The window reached [`BM25_WINDOW_MAX`] before `limit` eligible rows were found.
    pub stopped_at_max: bool,
}

/// Read a BM25 result list in growing windows until `limit` rows are eligible.
///
/// The first window is three times `limit`. `fetch(n)` returns the best `n` rows, and
/// `eligible(rows)` counts the rows that the role filter admits (the copies of one item count one
/// time). When fewer than `limit` rows are eligible, the window doubles, up to `max`. The rows of
/// the last window are returned with a report of how the window ended.
///
/// A failed `fetch` is never an empty, fully read list: the rows of the last window that was
/// read come back with `exhausted: false`, and the error is returned for the caller to report.
pub fn adaptive_window<T, E>(
    limit: usize,
    max: usize,
    mut fetch: impl FnMut(usize) -> Result<Vec<T>, E>,
    mut eligible: impl FnMut(&[T]) -> usize,
) -> (Vec<T>, OverFetch, Option<E>) {
    let max = max.max(1);
    let mut window = limit.saturating_mul(3).clamp(1, max);
    let mut read = (Vec::new(), window);
    loop {
        let rows = match fetch(window) {
            Ok(rows) => rows,
            Err(error) => {
                let (rows, window) = read;
                let over_fetch = OverFetch {
                    window,
                    exhausted: false,
                    stopped_at_max: false,
                };
                return (rows, over_fetch, Some(error));
            }
        };
        let exhausted = rows.len() < window;
        if exhausted || eligible(&rows) >= limit {
            return (
                rows,
                OverFetch {
                    window,
                    exhausted,
                    stopped_at_max: false,
                },
                None,
            );
        }
        if window >= max {
            return (
                rows,
                OverFetch {
                    window,
                    exhausted,
                    stopped_at_max: true,
                },
                None,
            );
        }
        read = (rows, window);
        window = window.saturating_mul(2).min(max);
    }
}

fn classify_crates(nodes: &BTreeMap<NodeId, Node>) -> BTreeMap<NodeId, CrateClass> {
    let crates: Vec<(NodeId, &Node, Option<String>)> = nodes
        .iter()
        .filter(|(_, node)| node.kind == NodeKind::Crate)
        .map(|(id, node)| (*id, node, crate_root_file(nodes, *id, node)))
        .collect();
    let mut classes = BTreeMap::new();
    for (id, node, root) in &crates {
        let class = match node.crate_target_kind.as_deref() {
            Some("lib") => CrateClass::Library,
            Some("bin" | "build") => CrateClass::Program,
            Some("example") => CrateClass::Example,
            Some("bench") => CrateClass::Bench,
            Some("test") => {
                // A `cfg(test)` copy has the same crate name and the same root source file as its
                // base compilation; an integration-test target has neither.
                let base = root.as_ref().and_then(|root| {
                    crates
                        .iter()
                        .filter(|(other, other_node, other_root)| {
                            other != id
                                && other_node.crate_target_kind.as_deref() != Some("test")
                                && other_node.qualified_name == node.qualified_name
                                && other_root.as_ref() == Some(root)
                        })
                        .min_by_key(|(other, other_node, _)| {
                            (
                                base_kind_rank(other_node.crate_target_kind.as_deref()),
                                *other,
                            )
                        })
                        .map(|(other, _, _)| *other)
                });
                base.map_or(CrateClass::TestTarget, CrateClass::TestCopy)
            }
            _ => CrateClass::Unknown,
        };
        classes.insert(*id, class);
    }
    classes
}

fn base_kind_rank(kind: Option<&str>) -> u8 {
    match kind {
        Some("lib") => 0,
        Some("bin") => 1,
        Some("build") => 2,
        Some("example") => 3,
        Some("bench") => 4,
        _ => 5,
    }
}

/// The source file of a crate's root module.
fn crate_root_file(nodes: &BTreeMap<NodeId, Node>, id: NodeId, krate: &Node) -> Option<String> {
    nodes
        .values()
        .find(|node| {
            node.kind == NodeKind::Module
                && node.parent_id == Some(id)
                && node.qualified_name == krate.qualified_name
        })
        .and_then(|root| {
            root.module_source_file
                .clone()
                .or_else(|| root.file.clone())
        })
}

/// For each compilation, the compilations that link it (`ExternCrateImport` bindings from their
/// root module).
fn compilation_dependents(
    rtxn: &rmc_graph_store::GraphReadTxn<'_>,
    nodes: &BTreeMap<NodeId, Node>,
) -> Result<BTreeMap<NodeId, BTreeSet<NodeId>>> {
    let mut dependents: BTreeMap<NodeId, BTreeSet<NodeId>> = BTreeMap::new();
    for row in rtxn.bindings()? {
        let (_, binding) = row?;
        if binding.kind != BindingKind::ExternCrateImport {
            continue;
        }
        let Some(consumer) = nodes
            .get(&binding.from_module)
            .and_then(|node| node.crate_id)
        else {
            continue;
        };
        let Some(target) = nodes.get(&binding.target) else {
            continue;
        };
        let provider = match target.kind {
            NodeKind::Crate => binding.target,
            NodeKind::Module | NodeKind::Item => match target.crate_id {
                Some(provider) => provider,
                None => continue,
            },
            NodeKind::Workspace | NodeKind::ExternalSymbol => continue,
        };
        if provider != consumer {
            dependents.entry(provider).or_default().insert(consumer);
        }
    }
    Ok(dependents)
}

/// The libraries that only test, example, and bench compilations reach, directly or through
/// other such libraries. A library with no dependent in another package is a product, not
/// support code: a package's own tests, examples, and benches always link its library.
/// Topology sees only this workspace, so a library must also declare itself support code by
/// name or path (`declares_test_support`): another workspace may link it as a product.
fn test_support_libraries(
    nodes: &BTreeMap<NodeId, Node>,
    classes: &BTreeMap<NodeId, CrateClass>,
    dependents: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    package_dirs: &BTreeMap<NodeId, Option<String>>,
) -> BTreeSet<NodeId> {
    let other_package = |library: NodeId, consumer: NodeId| match (
        package_dirs.get(&library).cloned().flatten(),
        package_dirs.get(&consumer).cloned().flatten(),
    ) {
        (Some(library), Some(consumer)) => library != consumer,
        // Without a known package, the consumer may be the library's own test: it is no
        // evidence of support code.
        _ => false,
    };
    let mut candidates: BTreeSet<NodeId> = classes
        .iter()
        .filter(|(id, class)| {
            **class == CrateClass::Library
                && dependents
                    .get(id)
                    .is_some_and(|consumers| consumers.iter().any(|c| other_package(**id, *c)))
                && nodes.get(id).is_some_and(|krate| {
                    let dir = package_dirs.get(id).cloned().flatten();
                    declares_test_support(&krate.qualified_name, dir.as_deref())
                })
        })
        .map(|(id, _)| *id)
        .collect();
    loop {
        let removed: Vec<NodeId> = candidates
            .iter()
            .copied()
            .filter(|library| {
                dependents
                    .get(library)
                    .into_iter()
                    .flatten()
                    .any(|consumer| {
                        let class = classes
                            .get(consumer)
                            .copied()
                            .unwrap_or(CrateClass::Unknown);
                        !(class.is_non_production_consumer()
                            || (class == CrateClass::Library && candidates.contains(consumer)))
                    })
            })
            .collect();
        if removed.is_empty() {
            return candidates;
        }
        for library in removed {
            candidates.remove(&library);
        }
    }
}

/// The package directory of each compilation, from the source file of its root module.
fn package_dirs(
    nodes: &BTreeMap<NodeId, Node>,
    classes: &BTreeMap<NodeId, CrateClass>,
) -> BTreeMap<NodeId, Option<String>> {
    classes
        .keys()
        .map(|id| {
            let dir = nodes
                .get(id)
                .and_then(|krate| crate_root_file(nodes, *id, krate))
                .and_then(|root| package_dir(&root));
            (*id, dir)
        })
        .collect()
}

/// The package directory of a workspace-relative target root, from Cargo's target directory
/// layout (`src/`, `tests/`, `examples/`, `benches/`, `build.rs`). `None` when the root does not
/// follow it.
fn package_dir(root: &str) -> Option<String> {
    let path = format!("/{root}");
    let marker = ["/src/", "/tests/", "/examples/", "/benches/"]
        .iter()
        .filter_map(|marker| path.rfind(marker))
        .max();
    if let Some(index) = marker {
        return Some(path[1..index.max(1)].to_owned());
    }
    path.strip_suffix("/build.rs")
        .map(|dir| dir.get(1..).unwrap_or("").to_owned())
}

/// Name and path segments by which a library declares itself test-support code.
const TEST_SUPPORT_SEGMENTS: [&str; 8] = [
    "test", "tests", "testing", "fixture", "fixtures", "mock", "mocks", "support",
];

/// Whether a segment of the crate name or of its package directory is a test-support segment.
fn declares_test_support(crate_name: &str, package_dir: Option<&str>) -> bool {
    let name = crate_name.split(['_', '-']);
    let dir = package_dir
        .into_iter()
        .flat_map(|dir| dir.split(['/', '-', '_']));
    name.chain(dir).any(|segment| {
        TEST_SUPPORT_SEGMENTS
            .iter()
            .any(|support| segment.eq_ignore_ascii_case(support))
    })
}

/// Item and module equivalence classes: `(representative, members)`. Members are the copies of
/// one source item in different compilations: the nodes with one Frontend copy key (on-point
/// slice 3a). The representative follows the source-equivalence rule of qualified-name lookup.
fn equivalence_classes(
    snap: &OpenedSnapshot,
    rtxn: &rmc_graph_store::GraphReadTxn<'_>,
    nodes: &BTreeMap<NodeId, Node>,
) -> Result<Vec<(NodeId, Vec<NodeId>)>> {
    let mut by_key: BTreeMap<CopyKey, Vec<(NodeId, Node)>> = BTreeMap::new();
    let mut keyed = HashSet::new();
    for (id, key) in rtxn.copy_keys()? {
        if let Some(node) = nodes.get(&id)
            && matches!(node.kind, NodeKind::Item | NodeKind::Module)
        {
            by_key.entry(key).or_default().push((id, node.clone()));
            keyed.insert(id);
        }
    }
    let mut classes = Vec::new();
    // Every node of a published snapshot has a key; a node without one has no copy.
    for (id, node) in nodes {
        if matches!(node.kind, NodeKind::Item | NodeKind::Module) && !keyed.contains(id) {
            classes.push((*id, vec![*id]));
        }
    }
    for bucket in by_key.into_values() {
        push_equivalent(snap, rtxn, bucket, &mut classes)?;
    }
    Ok(classes)
}

/// Crate classes: `(representative, members)`, by the Frontend copy key (a crate and its
/// `cfg(test)` copy share the key of their root module). The representative is the member that is
/// not a `test` compilation (a library before a binary), then the lowest id.
fn crate_copy_classes(
    rtxn: &rmc_graph_store::GraphReadTxn<'_>,
    nodes: &BTreeMap<NodeId, Node>,
) -> Result<Vec<(NodeId, Vec<NodeId>)>> {
    let mut by_key: BTreeMap<CopyKey, Vec<NodeId>> = BTreeMap::new();
    for (id, key) in rtxn.copy_keys()? {
        if nodes
            .get(&id)
            .is_some_and(|node| node.kind == NodeKind::Crate)
        {
            by_key.entry(key).or_default().push(id);
        }
    }
    Ok(by_key
        .into_values()
        .map(|mut members| {
            members.sort();
            let representative = *members
                .iter()
                .min_by_key(|id| {
                    let kind = nodes
                        .get(id)
                        .and_then(|node| node.crate_target_kind.as_deref());
                    (kind == Some("test"), base_kind_rank(kind), **id)
                })
                .expect("a class has a member");
            (representative, members)
        })
        .collect())
}

fn push_equivalent(
    snap: &OpenedSnapshot,
    rtxn: &rmc_graph_store::GraphReadTxn<'_>,
    bucket: Vec<(NodeId, Node)>,
    classes: &mut Vec<(NodeId, Vec<NodeId>)>,
) -> Result<()> {
    if bucket.len() > 1 {
        if let Some((representative, _)) = snap.source_equivalent_representative(rtxn, &bucket)? {
            classes.push((
                representative,
                bucket.into_iter().map(|(id, _)| id).collect(),
            ));
            return Ok(());
        }
    }
    for (id, _) in bucket {
        classes.push((id, vec![id]));
    }
    Ok(())
}

/// The `Declarations` gaps of kind `UnknownCfg`: the declaration at the gap may or may not exist
/// in the compilation that records it. Read once for each file.
struct UnknownCfgGaps<'a> {
    snap: &'a OpenedSnapshot,
    classes: &'a BTreeMap<NodeId, CrateClass>,
    file_ids: &'a HashMap<String, SourceFileId>,
    /// Item and module spans by parent and file, so that a gap inside a child does not count
    /// for its parent.
    children: HashMap<(NodeId, String), Vec<(u32, u32)>>,
    by_file: HashMap<String, Vec<(NodeId, (u32, u32))>>,
}

impl<'a> UnknownCfgGaps<'a> {
    fn new(
        snap: &'a OpenedSnapshot,
        classes: &'a BTreeMap<NodeId, CrateClass>,
        file_ids: &'a HashMap<String, SourceFileId>,
        nodes: &BTreeMap<NodeId, Node>,
    ) -> Self {
        let mut children: HashMap<(NodeId, String), Vec<(u32, u32)>> = HashMap::new();
        for node in nodes.values() {
            if !matches!(node.kind, NodeKind::Item | NodeKind::Module) {
                continue;
            }
            if let (Some(parent), Some(file), Some(span)) =
                (node.parent_id, node.file.as_ref(), node.span)
            {
                children
                    .entry((parent, file.clone()))
                    .or_default()
                    .push(span);
            }
        }
        Self {
            snap,
            classes,
            file_ids,
            children,
            by_file: HashMap::new(),
        }
    }

    /// Whether the base copy of the test-only `node` may be missing only because of an unknown
    /// `cfg`. That is the case when a compilation outside test mode records an `UnknownCfg`
    /// declaration gap that `node`'s own compilation does not record, in the head of `node` or of
    /// a module that contains it: inside its span, but not inside one of its children.
    fn covers_node_or_ancestor(&mut self, nodes: &BTreeMap<NodeId, Node>, node: NodeId) -> bool {
        let own_compilation = nodes.get(&node).and_then(|node| node.crate_id);
        let mut current = Some(node);
        for _ in 0..MAX_ANCESTOR_STEPS {
            let Some(id) = current else { return false };
            let Some(node) = nodes.get(&id) else {
                return false;
            };
            if !matches!(node.kind, NodeKind::Item | NodeKind::Module) {
                return false;
            }
            if let (Some(file), Some((start, end))) = (node.file.as_ref(), node.span) {
                let children = self
                    .children
                    .get(&(id, file.clone()))
                    .cloned()
                    .unwrap_or_default();
                let classes = self.classes;
                let gaps = self.gaps(file);
                let own: BTreeSet<(u32, u32)> = gaps
                    .iter()
                    .filter(|(compilation, _)| Some(*compilation) == own_compilation)
                    .map(|(_, span)| *span)
                    .collect();
                let decisive = gaps.iter().any(|(compilation, (gap_start, gap_end))| {
                    let outside_test_mode = !classes
                        .get(compilation)
                        .is_some_and(|class| class.is_test());
                    outside_test_mode
                        && !own.contains(&(*gap_start, *gap_end))
                        && start <= *gap_start
                        && *gap_end <= end
                        && !children.iter().any(|(child_start, child_end)| {
                            child_start <= gap_start && gap_end <= child_end
                        })
                });
                if decisive {
                    return true;
                }
            }
            current = node.parent_id;
        }
        false
    }

    fn gaps(&mut self, file: &str) -> &[(NodeId, (u32, u32))] {
        if !self.by_file.contains_key(file) {
            let gaps = self.read_gaps(file);
            self.by_file.insert(file.to_owned(), gaps);
        }
        &self.by_file[file]
    }

    fn read_gaps(&self, file: &str) -> Vec<(NodeId, (u32, u32))> {
        let Some(file_id) = self.file_ids.get(file) else {
            return Vec::new();
        };
        // A gap index that cannot be read gives no evidence: the item keeps its role.
        let Ok(gaps) = self.snap.resolution_gaps_for_source_file(*file_id) else {
            return Vec::new();
        };
        gaps.into_iter()
            .filter(|gap| {
                gap.reason == ResolutionGapKind::UnknownCfg
                    && gap.capability == SemanticCapability::Declarations
            })
            .filter_map(|gap| {
                let compilation = match &gap.scope {
                    ResolutionScope::SourceFile { compilation, .. } => *compilation,
                    ResolutionScope::Compilation(compilation) => *compilation,
                    ResolutionScope::Workspace(_) | ResolutionScope::SemanticNode(_) => {
                        return None;
                    }
                };
                Some((compilation, gap.span?))
            })
            .collect()
    }
}

/// Resolve a virtual expansion file (`__rmc_expansion/<id>.rs`) back to its outermost physical
/// macro/derive call site and a compilation-free canonical key so generated sites outside any
/// generated item (e.g. `impl Trait for Type` headers) collapse across `lib` and `cfg(test)`
/// compilations and inherit the role of their macro call site.
fn resolve_virtual_origin(
    fact: &SourceFileFact,
    source_files: &HashMap<SourceFileId, SourceFileFact>,
    origins: &HashMap<ExpansionFactId, ExpansionOriginFact>,
) -> Option<VirtualFileOrigin> {
    let leaf_id = fact.expansion_id()?;
    let leaf = origins.get(&leaf_id)?;
    let mut current = leaf;
    let mut nested = Vec::new();
    for _ in 0..MAX_ANCESTOR_STEPS {
        if let Some(parent_id) = current.parent {
            nested.push(format!(
                "{}-{}#{}",
                current.call_site.start, current.call_site.end, current.ordinal
            ));
            current = origins.get(&parent_id)?;
            continue;
        }
        let caller = source_files.get(&current.call_site.file)?;
        if !caller.is_virtual() {
            let root_span = (current.call_site.start, current.call_site.end);
            let mut key = format!("expansion:{}:{}-{}", caller.path, root_span.0, root_span.1);
            for step in nested.iter().rev() {
                key.push('/');
                key.push_str(step);
            }
            key.push(':');
            key.push_str(&leaf.output_hash);
            return Some(VirtualFileOrigin {
                root_file: caller.path.clone(),
                root_span,
                canonical_file_key: key,
            });
        }
        let parent_id = caller.expansion_id()?;
        nested.push(format!(
            "{}-{}#{}",
            current.call_site.start, current.call_site.end, current.ordinal
        ));
        current = origins.get(&parent_id)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_dir_follows_the_cargo_target_layout() {
        assert_eq!(package_dir("src/lib.rs").as_deref(), Some(""));
        assert_eq!(package_dir("app/src/lib.rs").as_deref(), Some("app"));
        assert_eq!(package_dir("app/tests/it.rs").as_deref(), Some("app"));
        assert_eq!(package_dir("app/examples/demo.rs").as_deref(), Some("app"));
        assert_eq!(package_dir("app/benches/b.rs").as_deref(), Some("app"));
        assert_eq!(package_dir("app/build.rs").as_deref(), Some("app"));
        assert_eq!(package_dir("build.rs").as_deref(), Some(""));
        assert_eq!(
            package_dir("tests/support/fixtures/src/lib.rs").as_deref(),
            Some("tests/support/fixtures")
        );
        assert_eq!(
            package_dir("tests/support/fixtures/tests/it.rs").as_deref(),
            Some("tests/support/fixtures")
        );
        assert_eq!(package_dir("odd/root.rs"), None);
    }

    #[test]
    fn filter_admits_production_and_unknown_always() {
        for filter in [RoleFilter::PRODUCTION, RoleFilter::ALL] {
            assert!(filter.admits(CodeRole::Production));
            assert!(filter.admits(CodeRole::Unknown));
        }
        assert!(!RoleFilter::PRODUCTION.admits(CodeRole::Test));
        assert!(!RoleFilter::PRODUCTION.admits(CodeRole::TestSupport));
        assert!(!RoleFilter::PRODUCTION.admits(CodeRole::ExampleBench));
        assert!(RoleFilter::ALL.admits(CodeRole::Test));
        assert!(RoleFilter::ALL.admits(CodeRole::TestSupport));
        assert!(RoleFilter::ALL.admits(CodeRole::ExampleBench));
    }

    #[test]
    fn legacy_skip_parameter_maps_to_include_tests_with_a_diagnostic() {
        let (filter, diagnostic) = RoleFilter::from_request(None, None, Some(false));
        assert!(filter.include_tests);
        assert!(diagnostic.is_some_and(|text| text.contains("include_tests")));
        let (filter, _) = RoleFilter::from_request(None, None, Some(true));
        assert!(!filter.include_tests);
        let (filter, diagnostic) = RoleFilter::from_request(Some(false), Some(true), None);
        assert_eq!(
            filter,
            RoleFilter {
                include_tests: false,
                include_examples: true
            }
        );
        assert!(diagnostic.is_none());
        // The new parameter wins over the old one.
        let (filter, _) = RoleFilter::from_request(Some(true), None, Some(true));
        assert!(filter.include_tests);
        assert_eq!(
            RoleFilter::from_request(None, None, None).0,
            RoleFilter::PRODUCTION
        );
    }

    #[test]
    fn precedence_order_is_test_support_production_example_test_unknown() {
        let mut roles = [
            CodeRole::Unknown,
            CodeRole::Test,
            CodeRole::ExampleBench,
            CodeRole::Production,
            CodeRole::TestSupport,
        ];
        roles.sort_by_key(|role| std::cmp::Reverse(role.precedence()));
        assert_eq!(
            roles,
            [
                CodeRole::TestSupport,
                CodeRole::Production,
                CodeRole::ExampleBench,
                CodeRole::Test,
                CodeRole::Unknown
            ]
        );
    }

    #[test]
    fn excluded_counts_record_only_filtered_roles() {
        let mut counts = ExcludedByRole::default();
        for role in [
            CodeRole::Test,
            CodeRole::Test,
            CodeRole::TestSupport,
            CodeRole::ExampleBench,
            CodeRole::Production,
            CodeRole::Unknown,
        ] {
            counts.record(role);
        }
        assert_eq!(
            counts,
            ExcludedByRole {
                test: 2,
                test_support: 1,
                example_bench: 1
            }
        );
        assert_eq!(counts.total(), 4);
    }

    #[test]
    fn virtual_expansion_sites_collapse_across_compilations_and_inherit_root_role() {
        let prod_node = NodeId::from_raw_bytes([0x11; 32]);
        let test_node = NodeId::from_raw_bytes([0x22; 32]);
        let mut map = RoleMap::default();
        map.compiled_files.insert("src/record.rs".to_owned());
        map.compiled_files
            .insert("__rmc_expansion/lib.rs".to_owned());
        map.compiled_files
            .insert("__rmc_expansion/test.rs".to_owned());
        map.compiled_files
            .insert("__rmc_expansion/test_only.rs".to_owned());
        map.roles.insert(prod_node, CodeRole::Production);
        map.roles.insert(test_node, CodeRole::Test);
        map.file_nodes.insert(
            "src/record.rs".to_owned(),
            vec![(10, 50, prod_node), (60, 120, test_node)],
        );
        map.virtual_origins.insert(
            "__rmc_expansion/lib.rs".to_owned(),
            VirtualFileOrigin {
                root_file: "src/record.rs".to_owned(),
                root_span: (10, 50),
                canonical_file_key: "expansion:src/record.rs:10-50:deadbeef".to_owned(),
            },
        );
        map.virtual_origins.insert(
            "__rmc_expansion/test.rs".to_owned(),
            VirtualFileOrigin {
                root_file: "src/record.rs".to_owned(),
                root_span: (10, 50),
                canonical_file_key: "expansion:src/record.rs:10-50:deadbeef".to_owned(),
            },
        );
        map.virtual_origins.insert(
            "__rmc_expansion/test_only.rs".to_owned(),
            VirtualFileOrigin {
                root_file: "src/record.rs".to_owned(),
                root_span: (60, 120),
                canonical_file_key: "expansion:src/record.rs:60-120:cafebabe".to_owned(),
            },
        );

        let prod_crate = NodeId::from_raw_bytes([0x01; 32]);
        let test_crate = NodeId::from_raw_bytes([0x02; 32]);
        map.node_crates.insert(prod_node, prod_crate);
        map.node_crates.insert(test_node, test_crate);
        assert_eq!(map.crate_of_node(prod_node), Some(prod_crate));
        assert_eq!(map.crate_of_node(test_node), Some(test_crate));
        assert_eq!(
            map.virtual_origin("__rmc_expansion/lib.rs"),
            Some(("src/record.rs", (10, 50)))
        );
        assert_eq!(map.virtual_origin("src/record.rs"), None);
        assert_eq!(
            map.site_key("__rmc_expansion/lib.rs", (12, 28)),
            map.site_key("__rmc_expansion/test.rs", (12, 28)),
            "same expansion in lib and test compilations must collapse to one SiteKey"
        );
        assert_eq!(
            map.role_of_span("__rmc_expansion/lib.rs", (12, 28)),
            CodeRole::Production
        );
        assert_eq!(
            map.role_of_span("__rmc_expansion/test_only.rs", (4, 16)),
            CodeRole::Test,
            "generated site from a #[cfg(test)] macro call must not fall back to Unknown"
        );
        assert_eq!(
            map.role_of_file("__rmc_expansion/test_only.rs"),
            CodeRole::Test
        );
    }
}
