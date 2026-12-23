//! Pure parsing and chunking for bytes already admitted by `WorkspaceFs`.

use crate::graph_chunks::GraphChunkIndex;
use crate::memory::MemoryMonitor;
use crate::{error::IndexingError, file_processor::FileProcessor};
use cargo_metadata::MetadataCommand;
use rmc_config::config::IndexerCoreConfig;
use rmc_engine_chunker::{ChunkContextSource, ChunkSplitConfig, ChunkSymbol, Chunker, CodeChunk};
use rmc_engine_embeddings::EmbeddingBackend;
use rmc_engine_parser::RustParser;
use rmc_graph_model::RustEdition;
use rmc_workspace_fs::{
    FileKind, MAX_DEADLINE_MS, MAX_FILES_OPENED, MAX_READ_BYTES, MAX_TRAVERSAL_DEPTH,
    MAX_TRAVERSAL_DIRECTORIES, TraversalLimits, WalkControl, WorkspaceFs, WorkspaceRel,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

#[derive(Debug)]
pub struct ProcessedFile {
    pub path: PathBuf,
    pub chunks: Vec<CodeChunk>,
}

/// Where syntax-only indexing gets the edition and module roots of a workspace (P11-D14). Only `CargoMetadata`
/// runs a process (`cargo metadata` in the workspace directory); the runtime chooses it for the labeled legacy
/// Cargo mode alone. `Supplied` carries editions read from a captured unit input set, `None` supplies no
/// edition: a file then parses under its graph edition, else the default edition (2021), and its module path is
/// the syntax-only heuristic. The source is part of the index marker ([`SyntaxEditionIndex::identity`]), so a
/// change of source changes the marker and index state built under another source is stale.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum EditionSource {
    CargoMetadata,
    Supplied(SuppliedEditions),
    #[default]
    None,
}

/// Editions of workspace target roots taken from supplied inputs, never from Cargo.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SuppliedEditions {
    roots: BTreeMap<PathBuf, BTreeSet<RustEdition>>,
    target_roots: BTreeSet<PathBuf>,
}

impl SuppliedEditions {
    /// One entry per workspace unit: the workspace-relative crate root file and its edition. The directory of a
    /// root file owns its modules, as a Cargo target does in [`SyntaxEditionIndex::load_cargo_metadata`].
    pub fn from_target_roots(roots: impl IntoIterator<Item = (PathBuf, RustEdition)>) -> Self {
        let mut supplied = Self::default();
        for (root_file, edition) in roots {
            if let Some(parent) = root_file.parent() {
                supplied
                    .roots
                    .entry(parent.to_path_buf())
                    .or_default()
                    .insert(edition);
            }
            supplied.target_roots.insert(root_file);
        }
        supplied
    }
}

/// Runs of `cargo metadata` by syntax-only indexing in this process. A process-wide counter (the runtime loads
/// editions on blocking threads), so a test that counts it runs alone in its test binary.
static CARGO_METADATA_RUNS: AtomicUsize = AtomicUsize::new(0);
pub fn cargo_metadata_runs() -> usize {
    CARGO_METADATA_RUNS.load(Ordering::SeqCst)
}

#[derive(Debug, Default, Eq, PartialEq)]
struct SyntaxEditionIndex {
    roots: BTreeMap<PathBuf, BTreeSet<RustEdition>>,
    /// Workspace-relative Cargo target root source files (`[lib] path`, bins, …).
    target_roots: BTreeSet<PathBuf>,
    cargo_workspace: bool,
    /// Roots come from supplied inputs. A file no root owns keeps the default edition instead of the Cargo
    /// policy skip: a supplied set may cover fewer targets than Cargo.
    supplied: bool,
}

impl SyntaxEditionIndex {
    fn load(
        workspace: &WorkspaceFs,
        source: &EditionSource,
    ) -> Result<Option<Self>, IndexingError> {
        Ok(match source {
            EditionSource::None => None,
            EditionSource::Supplied(supplied) => Some(Self {
                roots: supplied.roots.clone(),
                target_roots: supplied.target_roots.clone(),
                cargo_workspace: false,
                supplied: true,
            }),
            EditionSource::CargoMetadata => Some(Self::load_cargo_metadata(workspace)?),
        })
    }

    fn load_cargo_metadata(workspace: &WorkspaceFs) -> Result<Self, IndexingError> {
        let manifest = WorkspaceRel::new("Cargo.toml").expect("static Cargo manifest path");
        if workspace
            .stat_optional(&manifest)
            .map_err(|error| IndexingError::Parser(error.to_string()))?
            .is_none()
        {
            return Ok(Self::default());
        }
        // The label is the process directory: it names the admitted root again before any process starts.
        workspace
            .revalidate_admitted_label()
            .map_err(|error| IndexingError::Parser(error.to_string()))?;
        let root = workspace.admitted_label();
        CARGO_METADATA_RUNS.fetch_add(1, Ordering::SeqCst);
        let metadata = MetadataCommand::new()
            .current_dir(root)
            .manifest_path(root.join("Cargo.toml"))
            .exec()
            .map_err(|error| {
                IndexingError::Parser(format!(
                    "resolve current Cargo editions for syntax-only indexing: {error}"
                ))
            })?;
        let workspace_members = metadata
            .workspace_members
            .iter()
            .map(|id| id.repr.as_str())
            .collect::<BTreeSet<_>>();
        let mut roots = BTreeMap::<PathBuf, BTreeSet<RustEdition>>::new();
        let mut target_roots = BTreeSet::new();
        let mut package_dirs = BTreeSet::new();
        for package in metadata.packages {
            if !workspace_members.contains(package.id.repr.as_str()) {
                continue;
            }
            let package_root = package
                .manifest_path
                .parent()
                .and_then(|path| path.as_std_path().strip_prefix(root).ok())
                .map(Path::to_path_buf);
            if let Some(package_root) = &package_root {
                package_dirs.insert(package_root.clone());
            }
            for target in package.targets {
                let edition = RustEdition::parse(target.edition.as_str()).ok_or_else(|| {
                    IndexingError::Parser(format!(
                        "unsupported Cargo edition {} for target {}",
                        target.edition, target.name
                    ))
                })?;
                if let Some(package_root) = &package_root {
                    roots
                        .entry(package_root.clone())
                        .or_default()
                        .insert(edition);
                }
                if let Ok(target_root) = target.src_path.as_std_path().strip_prefix(root) {
                    target_roots.insert(target_root.to_path_buf());
                    if let Some(parent) = target_root.parent() {
                        roots
                            .entry(parent.to_path_buf())
                            .or_default()
                            .insert(edition);
                    }
                }
            }
        }
        load_explicit_nested_editions(workspace, &package_dirs, &mut roots)?;
        Ok(Self {
            roots,
            target_roots,
            cargo_workspace: true,
            supplied: false,
        })
    }

    fn edition(&self, path: &Path) -> Result<Option<RustEdition>, IndexingError> {
        let mut best_depth = None;
        let mut editions = BTreeSet::new();
        for (root, candidate_editions) in &self.roots {
            if !path.starts_with(root) {
                continue;
            }
            let depth = root.components().count();
            match best_depth {
                Some(best) if depth < best => continue,
                Some(best) if depth == best => {
                    editions.extend(candidate_editions.iter().copied());
                }
                _ => {
                    best_depth = Some(depth);
                    editions = candidate_editions.clone();
                }
            }
        }
        match editions.iter().copied().collect::<Vec<_>>().as_slice() {
            [edition] => Ok(Some(*edition)),
            [] if !self.cargo_workspace => Ok(None),
            [] => Err(IndexingError::PolicySkip(format!(
                "no current Cargo owning edition for {}",
                path.display()
            ))),
            _ => Err(IndexingError::Parser(format!(
                "multiple current Cargo owning editions for {}",
                path.display()
            ))),
        }
    }

    /// Module path for syntax-only chunks using Cargo target roots (not raw `src/` heuristics).
    ///
    /// Crate root files label as `crate`. Nested files under a target's module base
    /// (parent of the root file) become `crate::…` path segments; a trailing `mod`
    /// leaf is dropped. Returns `None` when no Cargo target owns the path.
    fn module_path_for(&self, path: &Path) -> Option<Vec<String>> {
        if !(self.cargo_workspace || self.supplied) || self.target_roots.is_empty() {
            return None;
        }
        if self.target_roots.contains(path) {
            return Some(vec!["crate".to_string()]);
        }
        let mut best_base: Option<(&Path, usize)> = None;
        for root_file in &self.target_roots {
            let base = root_file.parent().unwrap_or_else(|| Path::new(""));
            if !path.starts_with(base) {
                continue;
            }
            let depth = base.components().count();
            if best_base.is_some_and(|(_, best)| depth < best) {
                continue;
            }
            best_base = Some((base, depth));
        }
        let base = best_base?.0;
        let rel = path.strip_prefix(base).ok()?;
        let mut parts = vec!["crate".to_string()];
        for component in rel.components() {
            let name = component.as_os_str().to_str()?;
            let clean = name.strip_suffix(".rs").unwrap_or(name);
            if clean != "mod" {
                parts.push(clean.to_string());
            }
        }
        Some(parts)
    }

    fn identity(&self) -> String {
        let mut digest = Sha256::new();
        digest.update([u8::from(self.cargo_workspace) | u8::from(self.supplied) << 1]);
        digest.update((self.roots.len() as u64).to_le_bytes());
        for (root, editions) in &self.roots {
            let bytes = root.as_os_str().as_encoded_bytes();
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
            digest.update((editions.len() as u64).to_le_bytes());
            for edition in editions {
                let bytes = edition.as_str().as_bytes();
                digest.update((bytes.len() as u64).to_le_bytes());
                digest.update(bytes);
            }
        }
        digest.update((self.target_roots.len() as u64).to_le_bytes());
        for root in &self.target_roots {
            let bytes = root.as_os_str().as_encoded_bytes();
            digest.update((bytes.len() as u64).to_le_bytes());
            digest.update(bytes);
        }
        format!("{:x}", digest.finalize())
    }
}

/// The source directories of a package at the workspace root, as in the Frontend's shared
/// `rmc_graph_store::workspace_source_roots` rule.
const ROOT_PACKAGE_SOURCE_DIRS: [&str; 4] = ["src", "tests", "examples", "benches"];

/// Where the nested-manifest walk starts: each package directory, or the source directories of a
/// package at the workspace root. Minimal: a start inside another start is dropped, so no
/// directory is walked twice.
fn nested_manifest_walk_starts(package_dirs: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let mut starts: BTreeSet<PathBuf> = BTreeSet::new();
    for directory in package_dirs {
        if directory.as_os_str().is_empty() {
            starts.extend(ROOT_PACKAGE_SOURCE_DIRS.iter().map(PathBuf::from));
        } else {
            starts.insert(directory.clone());
        }
    }
    let mut minimal: Vec<PathBuf> = Vec::new();
    for start in starts {
        if !minimal.iter().any(|kept| start.starts_with(kept)) {
            minimal.push(start);
        }
    }
    minimal
}

/// Cargo metadata omits fixture crates that are nested under a workspace package. Their
/// explicit package edition still governs their source and is safer than inheriting the
/// enclosing package's edition merely from a path prefix.
///
/// Only the package directories that Cargo metadata reports are walked, each within its own
/// bounds; a package at the workspace root walks only its source trees
/// (`ROOT_PACKAGE_SOURCE_DIRS`), so documentation and scratch trees beside the packages are never
/// visited.
fn load_explicit_nested_editions(
    workspace: &WorkspaceFs,
    package_dirs: &BTreeSet<PathBuf>,
    roots: &mut BTreeMap<PathBuf, BTreeSet<RustEdition>>,
) -> Result<(), IndexingError> {
    let mut manifests = Vec::new();
    for start in nested_manifest_walk_starts(package_dirs) {
        let Ok(relative) = WorkspaceRel::from_path(&start) else {
            continue;
        };
        let is_directory = workspace
            .stat_optional(&relative)
            .map_err(|error| IndexingError::Parser(error.to_string()))?
            .is_some_and(|identity| identity.file_type() == FileKind::Directory);
        if !is_directory {
            continue;
        }
        workspace
            .walk_bounded_skipping_symlinks(
                &relative,
                TraversalLimits {
                    max_visited_entries: MAX_FILES_OPENED,
                    max_directories: MAX_TRAVERSAL_DIRECTORIES,
                    max_depth: MAX_TRAVERSAL_DEPTH,
                    deadline: Duration::from_millis(MAX_DEADLINE_MS),
                },
                |path, identity| {
                    if identity.file_type() == FileKind::Directory
                        && path
                            .to_path_buf()
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| {
                                matches!(
                                    name,
                                    "target" | "vendor" | ".git" | ".jj" | ".direnv" | ".skeleton"
                                )
                            })
                    {
                        return Ok(WalkControl::SkipDirectory);
                    }
                    if identity.file_type() == FileKind::Regular
                        && identity.size() <= MAX_READ_BYTES as u64
                        && path
                            .to_path_buf()
                            .file_name()
                            .is_some_and(|name| name == "Cargo.toml")
                    {
                        manifests.push(path.clone());
                    }
                    Ok(WalkControl::Continue)
                },
            )
            .map_err(|error| IndexingError::Parser(error.to_string()))?;
    }

    for manifest in manifests {
        let read = workspace
            .read_bounded(&manifest, MAX_READ_BYTES)
            .map_err(|error| IndexingError::Parser(error.to_string()))?;
        let Ok(text) = std::str::from_utf8(read.bytes()) else {
            continue;
        };
        let Ok(value) = toml::from_str::<toml::Value>(text) else {
            continue;
        };
        let Some(edition) = value
            .get("package")
            .and_then(|package| package.get("edition"))
            .and_then(toml::Value::as_str)
            .and_then(RustEdition::parse)
        else {
            continue;
        };
        let root = manifest
            .to_path_buf()
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .to_path_buf();
        roots.entry(root).or_default().insert(edition);
    }
    Ok(())
}

pub struct IndexerCore {
    file_processor: FileProcessor,
    chunker: Chunker,
    chunk_split_config: ChunkSplitConfig,
    memory_monitor: Mutex<MemoryMonitor>,
    graph_chunks: Option<Arc<GraphChunkIndex>>,
    syntax_editions: Option<Arc<SyntaxEditionIndex>>,
    #[cfg(test)]
    chunk_token_override: Option<Arc<dyn Fn(&CodeChunk) -> Option<usize> + Send + Sync>>,
}

impl IndexerCore {
    pub fn with_backend(
        _cache_path: &Path,
        config: Option<IndexerCoreConfig>,
        _backend: EmbeddingBackend,
    ) -> Result<Self, IndexingError> {
        let config = config.unwrap_or_default().with_env_overrides();
        Ok(Self {
            file_processor: FileProcessor::new(config.max_file_size),
            chunker: Chunker::new(),
            chunk_split_config: chunk_split_config_from(&config),
            memory_monitor: Mutex::new(MemoryMonitor::new()),
            graph_chunks: None,
            syntax_editions: None,
            #[cfg(test)]
            chunk_token_override: None,
        })
    }

    fn count_chunk_raw_tokens(&self, _chunk: &CodeChunk) -> Option<usize> {
        #[cfg(test)]
        if let Some(counter) = self.chunk_token_override.as_ref() {
            return counter(_chunk);
        }
        None
    }

    pub fn should_process_file(&self, file_path: &Path, size: u64) -> bool {
        self.file_processor.should_process_file(file_path, size)
    }

    pub fn set_graph_snapshot(
        &mut self,
        snapshot: Option<&rmc_graph_store::OpenedSnapshot>,
    ) -> Result<(), IndexingError> {
        self.graph_chunks = snapshot
            .map(GraphChunkIndex::from_snapshot)
            .transpose()
            .map_err(|error| IndexingError::Parser(format!("read graph chunk facts: {error:#}")))?
            .map(Arc::new);
        Ok(())
    }

    pub fn set_current_syntax_editions(
        &mut self,
        workspace: Option<&WorkspaceFs>,
        source: &EditionSource,
    ) -> Result<(), IndexingError> {
        self.syntax_editions = workspace
            .map(|workspace| SyntaxEditionIndex::load(workspace, source))
            .transpose()?
            .flatten()
            .map(Arc::new);
        Ok(())
    }

    pub fn syntax_edition_identity(&self) -> Option<String> {
        self.syntax_editions
            .as_ref()
            .map(|editions| editions.identity())
    }

    pub fn process_source(
        &self,
        file_path: &Path,
        content: String,
    ) -> Result<ProcessedFile, IndexingError> {
        self.file_processor.check_secrets(file_path, &content)?;
        let graph_file = self
            .graph_chunks
            .as_ref()
            .and_then(|graph| graph.file(file_path, &content));
        let (symbols, imports) = if let Some(graph_file) = graph_file {
            (graph_file.symbols, graph_file.imports)
        } else {
            let module_path = self
                .syntax_editions
                .as_ref()
                .and_then(|editions| editions.module_path_for(file_path))
                .unwrap_or_else(|| self.chunker.syntax_module_path(file_path));
            let graph_edition = self
                .graph_chunks
                .as_ref()
                .and_then(|graph| graph.edition(file_path));
            let cargo_edition = self
                .syntax_editions
                .as_ref()
                .map_or(Ok(None), |editions| editions.edition(file_path));
            let preferred = match cargo_edition {
                Ok(Some(edition)) => Some(edition),
                Ok(None) => graph_edition,
                Err(_) if graph_edition.is_some() => graph_edition,
                Err(error) => return Err(error),
            };
            let symbols = parse_syntax_symbols(&content, preferred)?
                .into_iter()
                .map(|symbol| ChunkSymbol {
                    name: symbol.name,
                    kind: symbol.kind.as_str().to_string(),
                    module_path: module_path.clone(),
                    docstring: symbol.docstring,
                    attributes: Vec::new(),
                    start_line: symbol.range.start_line,
                    end_line: symbol.range.end_line,
                    start_byte: symbol.range.start_byte,
                    end_byte: symbol.range.end_byte,
                    outgoing_calls: Vec::new(),
                    semantic_node_id: None,
                    context_source: ChunkContextSource::SyntaxOnly,
                })
                .collect();
            (symbols, Vec::new())
        };
        let chunks = self
            .chunker
            .chunk_file(file_path, &content, &symbols, &imports)
            .map_err(|error| IndexingError::Parser(error.to_string()))?;
        let chunks =
            self.chunker
                .split_oversized_chunks(chunks, self.chunk_split_config, |chunk| {
                    self.count_chunk_raw_tokens(chunk)
                });
        if chunks.is_empty() {
            return Err(IndexingError::PolicySkip("no indexable symbols".into()));
        }
        Ok(ProcessedFile {
            path: file_path.to_path_buf(),
            chunks,
        })
    }

    pub fn calculate_safe_batch_size(&self) -> Result<usize, IndexingError> {
        let mut monitor = self
            .memory_monitor
            .lock()
            .map_err(|_| IndexingError::Cache("memory monitor lock poisoned".into()))?;
        monitor.refresh();
        let available_mb = monitor.available_bytes() / 1_000_000;
        Ok(((available_mb / 15).max(1) as usize)
            .min(num_cpus::get())
            .min(100))
    }
}

fn parse_syntax_symbols(
    content: &str,
    preferred: Option<RustEdition>,
) -> Result<Vec<rmc_engine_parser::Symbol>, IndexingError> {
    let edition = preferred.unwrap_or(RustEdition::Rust2021);
    let mut parser = RustParser::with_edition(edition);
    parser.parse_source(content).map_err(|error| {
        IndexingError::Parser(format!(
            "Rust source did not parse under edition {}: {error}",
            edition.as_str()
        ))
    })
}

fn chunk_split_config_from(config: &IndexerCoreConfig) -> ChunkSplitConfig {
    ChunkSplitConfig::new(config.chunk_target_tokens, config.chunk_hard_max_tokens)
}

#[cfg(test)]
#[path = "../tests/indexer_core_tests.rs"]
mod tests;
