// Source ownership checks for the MCP side of the frontend split.
#[cfg(target_os = "linux")]
mod path_policy {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    fn rust_sources(path: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                rust_sources(&path, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }

    /// Follow explicit flat source edges, not filename prefixes such as `build_inputs`.
    fn source_module_parents(files: &[PathBuf]) -> std::collections::BTreeMap<PathBuf, PathBuf> {
        let mut parents = std::collections::BTreeMap::new();
        for path in files
            .iter()
            .filter(|path| path.parent().is_some_and(|parent| parent.ends_with("src")))
        {
            for line in fs::read_to_string(path).unwrap().lines() {
                let Some(child) = line
                    .trim()
                    .strip_prefix("#[path = \"")
                    .and_then(|value| value.strip_suffix("\"]"))
                else {
                    continue;
                };
                let child = Path::new(child);
                if child.components().count() != 1
                    || child.extension().is_none_or(|extension| extension != "rs")
                {
                    continue;
                }
                let child = path.parent().unwrap().join(child);
                assert!(child.is_file(), "missing source child: {child:?}");
                assert!(
                    parents.insert(child, path.clone()).is_none(),
                    "source child has multiple owners"
                );
            }
        }
        parents
    }

    /// Keep source inventories keyed by the original module when its code moves into child modules.
    fn logical_source_module(
        path: &Path,
        parents: &std::collections::BTreeMap<PathBuf, PathBuf>,
    ) -> PathBuf {
        let mut module = path.to_path_buf();
        let mut seen = std::collections::BTreeSet::new();
        while let Some(parent) = parents.get(&module) {
            assert!(
                seen.insert(module.clone()),
                "source module cycle: {module:?}"
            );
            module = parent.clone();
        }
        module
    }

    /// Workspace member roots (virtual-workspace layout plan W2); a missing root contributes no files.
    const SOURCE_ROOTS: [&str; 2] = ["bin", "crates"];

    fn workspace_rust_sources(repo: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for root in SOURCE_ROOTS
            .map(|root| repo.join(root))
            .into_iter()
            .filter(|root| root.is_dir())
        {
            rust_sources(&root, &mut files);
        }
        files
    }

    fn contains_identifier(source: &str, expected: &str) -> bool {
        source
            .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
            .any(|identifier| identifier == expected)
    }

    #[test]
    fn admitted_workspace_label_callers_match_the_temporary_inventory() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let files = workspace_rust_sources(&repo);
        let parents = source_module_parents(&files);
        let mut calls = std::collections::BTreeMap::new();
        for path in files
            .into_iter()
            .filter(|path| path.to_string_lossy().contains("/src/"))
        {
            let count = fs::read_to_string(&path)
                .unwrap()
                .matches(".admitted_label()")
                .count();
            if count > 0 {
                let module = logical_source_module(&path, &parents);
                *calls
                    .entry(module.strip_prefix(&repo).unwrap().to_path_buf())
                    .or_insert(0usize) += count;
            }
        }
        let callers = calls.into_iter().collect::<Vec<_>>();
        // After the edit extraction, Slice 1/3/4 moves, audit hardening, and Option A source-refresh
        // unification, 24 MCP calls live in 8 explicit owner modules.
        // Same-crate child files retain their parent key; new crate owners have distinct keys.
        // It counts the WorkspaceFs, SourceRoot and ArtifactFs APIs; earlier certification: results/p05.md.
        assert_eq!(
            callers,
            vec![
                (
                    PathBuf::from("crates/rmc-indexing/rmc-indexing-sources/src/indexer_core.rs"),
                    1
                ),
                (
                    PathBuf::from("crates/rmc-runtime/rmc-runtime-context/src/build_inputs.rs"),
                    5
                ),
                (
                    PathBuf::from(
                        "crates/rmc-runtime/rmc-runtime-edit-sessions/src/edit_sessions.rs"
                    ),
                    1
                ),
                (
                    PathBuf::from("crates/rmc-runtime/rmc-runtime-search/src/readiness.rs"),
                    1
                ),
                (
                    PathBuf::from("crates/rmc-runtime/rmc-runtime-state/src/state.rs"),
                    11
                ),
                (
                    PathBuf::from("crates/rmc-tools/rmc-tools-lifecycle/src/edit.rs"),
                    1
                ),
                (
                    PathBuf::from("crates/rmc-tools/rmc-tools-lifecycle/src/graph_core_build.rs"),
                    3
                ),
                (
                    PathBuf::from("crates/rmc-tools/rmc-tools-workspace/src/workspace.rs"),
                    1
                ),
            ]
        );
    }

    #[test]
    fn graph_store_file_transfer_has_no_mcp_consumers() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let consumers: Vec<_> = workspace_rust_sources(&repo)
            .into_iter()
            .filter(|path| path.to_string_lossy().contains("/src/"))
            .filter(|path| {
                contains_identifier(&fs::read_to_string(path).unwrap(), "into_graph_store_file")
            })
            .collect();
        assert!(
            consumers.is_empty(),
            "unexpected MCP consumers: {consumers:?}"
        );
    }
}
