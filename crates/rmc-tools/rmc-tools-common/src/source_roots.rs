//! The workspace source roots as search starts (on-point walk fix).
//!
//! The rule itself is the Frontend's `rmc_graph_store::workspace_source_roots`: the directories
//! that can hold workspace Rust sources, read from the Cargo manifests without a process. This
//! module turns it into the start paths of the tools' index-free Rust scans (`by_content` with
//! `exact_literal`, the scan estimate of the structural audits), so those scans never walk the
//! documentation or scratch trees beside the packages.

use rmc_workspace_fs::{FileKind, MAX_READ_BYTES, WorkspaceFs, WorkspaceRel, WorkspaceRoot};
use std::collections::BTreeMap;
use std::path::Path;

/// Code role classified purely from a file's path inside its Cargo package (kNN fix 6.3).
/// Used only as a fallback when no fresh snapshot role map knows the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathCodeRole {
    Production,
    Test,
    ExampleBench,
}

/// One workspace package root discovered process-free from Cargo manifests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRoot {
    /// Workspace-relative package directory (`""` for a root package).
    pub dir: String,
    /// Rust crate name (from `[lib].name` or `[package].name` with `-` replaced by `_`).
    pub crate_name: Option<String>,
}

/// Workspace package roots for crate-name synthesis (kNN fix 6.2) and path-rule role fallback
/// (kNN fix 6.3), read process-free through [`WorkspaceFs`].
#[derive(Debug, Clone, Default)]
pub struct WorkspacePackages {
    /// Sorted longest `dir` first so nested packages match before parent packages.
    packages: Vec<PackageRoot>,
}

impl WorkspacePackages {
    /// Discover workspace packages from `workspace`'s Cargo manifests via
    /// `rmc_graph_store::workspace_source_roots`. Never starts a process.
    pub fn discover(workspace: &WorkspaceFs) -> Self {
        let mut by_dir: BTreeMap<String, Option<String>> = BTreeMap::new();
        if let Some(root_name) = read_package_crate_name(workspace, "") {
            by_dir.insert(String::new(), Some(root_name));
        }
        if let Some(roots) = rmc_graph_store::workspace_source_roots(workspace) {
            for root in roots.roots() {
                let text = root.to_string_lossy().replace('\\', "/");
                let text = text.trim_matches('/');
                if text.is_empty()
                    || matches!(text, "src" | "tests" | "examples" | "benches" | "build.rs")
                {
                    by_dir
                        .entry(String::new())
                        .or_insert_with(|| read_package_crate_name(workspace, ""));
                    continue;
                }
                if let Some(name) = read_package_crate_name(workspace, text) {
                    by_dir.insert(text.to_string(), Some(name));
                }
            }
        }
        let mut packages: Vec<PackageRoot> = by_dir
            .into_iter()
            .map(|(dir, crate_name)| PackageRoot { dir, crate_name })
            .collect();
        packages.sort_by(|a, b| {
            b.dir
                .len()
                .cmp(&a.dir.len())
                .then_with(|| a.dir.cmp(&b.dir))
        });
        Self { packages }
    }

    /// Find the deepest package containing workspace-relative `file`, returning the package and
    /// `file`'s path relative to that package directory.
    pub fn package_for_file<'a>(&self, file: &'a str) -> Option<(&PackageRoot, &'a str)> {
        let file = file.trim_start_matches("./");
        for pkg in &self.packages {
            if pkg.dir.is_empty() {
                return Some((pkg, file));
            }
            if let Some(rest) = file
                .strip_prefix(pkg.dir.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
            {
                return Some((pkg, rest));
            }
        }
        None
    }

    /// Rust crate name of the package containing workspace-relative `file`, if known.
    pub fn crate_name_for_file(&self, file: &str) -> Option<&str> {
        self.package_for_file(file)
            .and_then(|(pkg, _)| pkg.crate_name.as_deref())
    }

    /// Classify a workspace-relative `file` by its path inside its package root:
    /// - `<pkg>/tests/...` -> [`PathCodeRole::Test`]
    /// - `<pkg>/examples/...` or `<pkg>/benches/...` -> [`PathCodeRole::ExampleBench`]
    /// - `<pkg>/src/...` or `<pkg>/build.rs` -> [`PathCodeRole::Production`]
    /// - anything else -> `None` (caller treats as `CodeRole::Unknown`)
    pub fn path_role_for_file(&self, file: &str) -> Option<PathCodeRole> {
        let normalized = file.replace('\\', "/");
        let normalized = normalized.trim_start_matches("./");
        let rel = match self.package_for_file(normalized) {
            Some((_, rel)) => rel,
            // When no Cargo manifests were discovered (e.g. a bare crate root in tests), treat the
            // workspace root itself as the package root.
            None if self.packages.is_empty() => normalized,
            None => return None,
        };
        if rel.starts_with("tests/") {
            Some(PathCodeRole::Test)
        } else if rel.starts_with("examples/") || rel.starts_with("benches/") {
            Some(PathCodeRole::ExampleBench)
        } else if rel.starts_with("src/") || rel == "build.rs" {
            Some(PathCodeRole::Production)
        } else {
            None
        }
    }
}

/// Read `<dir>/Cargo.toml` through `workspace` and extract the crate name (`[lib].name`, else
/// `[package].name` with `-` converted to `_`). Returns `None` if no manifest or `[package]`
/// exists.
fn read_package_crate_name(workspace: &WorkspaceFs, dir: &str) -> Option<String> {
    let manifest_path = if dir.is_empty() {
        "Cargo.toml".to_string()
    } else {
        format!("{dir}/Cargo.toml")
    };
    let rel = WorkspaceRel::new(&manifest_path).ok()?;
    let stat = workspace.stat_optional(&rel).ok()??;
    if stat.file_type() != FileKind::Regular || stat.size() > MAX_READ_BYTES as u64 {
        return None;
    }
    let read = workspace.read_bounded(&rel, MAX_READ_BYTES).ok()?;
    let text = std::str::from_utf8(read.bytes()).ok()?;
    parse_cargo_toml_crate_name(text)
}

fn parse_cargo_toml_crate_name(text: &str) -> Option<String> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Other,
        Package,
        Lib,
    }
    let mut section = Section::Other;
    let mut package_name: Option<String> = None;
    let mut lib_name: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            let header = line.split('#').next().unwrap_or(line).trim();
            section = match header {
                "[package]" => Section::Package,
                "[lib]" => Section::Lib,
                _ => Section::Other,
            };
            continue;
        }
        if section == Section::Other {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "name" {
            continue;
        }
        let value = value.trim();
        let parsed = if let Some(rest) = value.strip_prefix('"') {
            rest.split('"').next().map(str::to_owned)
        } else if let Some(rest) = value.strip_prefix('\'') {
            rest.split('\'').next().map(str::to_owned)
        } else {
            None
        };
        if let Some(name) = parsed.filter(|name| !name.is_empty()) {
            match section {
                Section::Package => package_name = Some(name),
                Section::Lib => lib_name = Some(name),
                Section::Other => {}
            }
        }
    }
    lib_name.or_else(|| package_name.map(|name| name.replace('-', "_")))
}

/// The existing workspace source roots of `workspace` as workspace-relative start paths, sorted,
/// or `None` when a scan must keep the whole workspace: the layout cannot be read with
/// certainty, or the roots cover the whole workspace.
pub fn rust_source_search_starts(workspace: &Path) -> Option<Vec<String>> {
    let workspace = WorkspaceRoot::open(workspace).ok()?.handle();
    let roots = rmc_graph_store::workspace_source_roots(&workspace)?;
    if roots.is_whole_workspace() {
        return None;
    }
    Some(
        roots
            .roots()
            .filter(|root| {
                WorkspaceRel::from_path(root)
                    .ok()
                    .and_then(|relative| workspace.stat_optional(&relative).ok().flatten())
                    .is_some()
            })
            .filter_map(|root| root.to_str().map(str::to_owned))
            .collect(),
    )
}

#[cfg(test)]
#[path = "../tests/source_roots_tests.rs"]
mod tests;
