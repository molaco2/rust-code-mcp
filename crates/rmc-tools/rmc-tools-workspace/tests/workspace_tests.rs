use super::test_support::*;
use super::*;
use serde_json::json;
use std::fs;

#[tokio::test]
async fn listing_is_filtered_lexical_paginated_and_excludes_generated_trees() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("src/nested")).unwrap();
    fs::create_dir_all(temp.path().join("target/debug")).unwrap();
    fs::create_dir_all(temp.path().join(".git/objects")).unwrap();
    fs::create_dir_all(temp.path().join(".skeleton")).unwrap();
    fs::write(temp.path().join("src/z.rs"), "z").unwrap();
    fs::write(temp.path().join("src/a.rs"), "a").unwrap();
    fs::write(temp.path().join("src/nested/note.md"), "note").unwrap();
    fs::write(temp.path().join("target/debug/hidden.rs"), "hidden").unwrap();
    fs::write(temp.path().join(".git/objects/hidden"), "hidden").unwrap();
    fs::write(temp.path().join(".skeleton/hidden.rs"), "hidden").unwrap();

    let mut params = files_params(&temp);
    params.entry_type = WorkspaceEntryType::File;
    params.extensions = vec!["RS".to_string()];
    params.path_contains = Some("src/".to_string());
    params.limit = 1;
    let first = result_json(&workspace_files(params.clone()).await.unwrap());
    assert_eq!(first["total"], 2);
    assert_eq!(first["returned"], 1);
    assert_eq!(first["truncated"], true);
    assert!(first.get("workspace").is_none());
    assert!(first.get("entries").is_none());
    assert_eq!(first["paths"], "src/a.rs");
    assert_eq!(
        first["excluded_directories"],
        json!([".git", ".skeleton", "target"])
    );

    params.offset = 1;
    let second = result_json(&workspace_files(params.clone()).await.unwrap());
    assert_eq!(second["paths"], "src/z.rs");
    assert_eq!(second["truncated"], false);
    assert_eq!(
        second["excluded_directories"],
        json!([".git", ".skeleton", "target"])
    );
    assert!(!second.to_string().contains("hidden"));

    params.view = WorkspaceStatusView::Full;
    let second_full = result_json(&workspace_files(params).await.unwrap());
    assert!(second_full["workspace"].is_string());
    assert!(second_full.get("paths").is_none());
    assert_eq!(second_full["entries"][0]["path"], "src/z.rs");
    assert_eq!(second_full["entries"][0]["type"], "file");
    assert_eq!(second_full["entries"][0]["size_bytes"], 1);
}

/// Bug #3 regression: targeting an excluded path in `workspace_files` must return
/// a typed `excluded_path` error instead of silently returning an empty list.
#[tokio::test]
async fn listing_refuses_excluded_starting_paths_with_typed_error() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("target/debug")).unwrap();
    fs::create_dir_all(temp.path().join(".git/objects")).unwrap();
    fs::create_dir_all(temp.path().join(".rmc")).unwrap();
    fs::create_dir_all(temp.path().join(".skeleton")).unwrap();
    fs::write(temp.path().join("target/debug/out.rs"), "fn main() {}\n").unwrap();
    fs::write(temp.path().join(".git/config"), "[core]\n").unwrap();
    fs::write(temp.path().join(".rmc/meta"), "meta\n").unwrap();
    fs::write(temp.path().join(".skeleton/gen.rs"), "fn gen() {}\n").unwrap();

    for excluded in [
        "target",
        "target/debug",
        "target/debug/out.rs",
        ".git",
        ".rmc",
        ".skeleton",
        ".skeleton/gen.rs",
    ] {
        let mut params = files_params(&temp);
        params.path = Some(excluded.to_string());
        let error = workspace_files(params).await.expect_err(&format!(
            "excluded path {excluded} must fail with excluded_path"
        ));
        assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.pointer("/error/kind"))
                .and_then(serde_json::Value::as_str),
            Some("excluded_path"),
            "unexpected error for {excluded}: {error:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn listing_and_search_refuse_literal_backslash_path_aliases() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("foo")).unwrap();
    fs::write(temp.path().join("foo/bar.rs"), "needle in slash path\n").unwrap();
    fs::write(
        temp.path().join("foo\\bar.rs"),
        "needle in literal-backslash path\n",
    )
    .unwrap();

    let mut listing = files_params(&temp);
    listing.entry_type = WorkspaceEntryType::File;
    listing.extensions = vec!["rs".to_string()];
    assert_path_identity_unrepresentable(
        workspace_files(listing)
            .await
            .expect_err("listing must not alias a literal backslash to a separator"),
    );
    assert_path_identity_unrepresentable(
        workspace_search(search_params(&temp, "needle"))
            .await
            .expect_err("search must not label a literal-backslash file as a slash path"),
    );
}

#[cfg(unix)]
#[tokio::test]
async fn listing_and_search_refuse_non_utf8_path_aliases() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let temp = tempfile::tempdir().unwrap();
    let non_utf8 = OsString::from_vec(b"module-\xff.rs".to_vec());
    fs::write(temp.path().join(non_utf8), "needle in non-UTF-8 path\n").unwrap();

    let mut listing = files_params(&temp);
    listing.entry_type = WorkspaceEntryType::File;
    listing.extensions = vec!["rs".to_string()];
    assert_path_identity_unrepresentable(
        workspace_files(listing)
            .await
            .expect_err("listing must not serialize a non-UTF-8 path lossily"),
    );
    assert_path_identity_unrepresentable(
        workspace_search(search_params(&temp, "needle"))
            .await
            .expect_err("search must not serialize a non-UTF-8 path lossily"),
    );
}

#[tokio::test]
async fn listing_and_read_refuse_absolute_traversal_and_non_normalized_paths() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("file.txt"), "hello").unwrap();
    for path in ["/etc/passwd", "../outside", "./file.txt", "a//b", "a/"] {
        let mut params = files_params(&temp);
        params.path = Some(path.to_string());
        assert!(workspace_files(params).await.is_err(), "accepted {path}");
    }
    let error = workspace_read(read_params(
        &temp,
        "../outside",
        Some(WorkspaceReadRange::Bytes {
            offset: 0,
            length: 1,
        }),
        1,
    ))
    .await
    .expect_err("traversal must fail");
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(error.data.is_some(), "error should carry structured data");
}

#[cfg(unix)]
#[tokio::test]
async fn resolver_refuses_symlink_root_ancestor_and_file_and_nonregular_device() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("real")).unwrap();
    fs::write(temp.path().join("real/file.txt"), "hello").unwrap();
    symlink(temp.path().join("real"), temp.path().join("linked-root")).unwrap();
    symlink(temp.path().join("real"), temp.path().join("ancestor")).unwrap();
    symlink(
        temp.path().join("real/file.txt"),
        temp.path().join("file-link"),
    )
    .unwrap();

    assert!(
        WorkspaceResolver::new(&temp.path().join("linked-root").display().to_string()).is_err()
    );
    let resolver = WorkspaceResolver::new(&root(&temp)).unwrap();
    assert_eq!(resolver.root(), resolver.workspace().admitted_label());
    assert_eq!(
        resolver.api_root(),
        exact_api_path(resolver.workspace().admitted_label()).unwrap(),
    );
    assert!(resolver.resolve("ancestor/file.txt").is_err());
    assert!(resolver.resolve("file-link").is_err());

    let device = workspace_read(WorkspaceReadParams {
        workspace: "/dev".to_string(),
        path: "null".to_string(),
        range: Some(WorkspaceReadRange::Bytes {
            offset: 0,
            length: 1,
        }),
        max_bytes: 1,
        utf8: WorkspaceUtf8Policy::Strict,
        line_numbers: None,
        view: WorkspaceStatusView::Compact,
    })
    .await;
    assert!(device.is_err(), "device reads must be refused");
}

fn entry_paths(payload: &serde_json::Value) -> Vec<String> {
    if let Some(paths) = payload.get("paths").and_then(serde_json::Value::as_str) {
        return paths.lines().map(str::to_string).collect();
    }
    if payload["returned"].as_u64() == Some(0) && payload.get("entries").is_none() {
        return Vec::new();
    }
    payload["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|entry| entry["path"].as_str().expect("entry path").to_string())
        .collect()
}

async fn list_with_depth(
    temp: &tempfile::TempDir,
    path: Option<&str>,
    entry_type: WorkspaceEntryType,
    max_depth: Option<usize>,
    limit: usize,
) -> serde_json::Value {
    let mut params = files_params(temp);
    params.path = path.map(str::to_string);
    params.entry_type = entry_type;
    params.max_depth = max_depth;
    params.limit = limit;
    result_json(&workspace_files(params).await.unwrap())
}

#[tokio::test]
async fn listing_respects_max_depth_relative_to_start_path_and_refuses_zero() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("crates/core/src")).unwrap();
    for rel in ["Cargo.toml", "crates/README.md", "crates/core/src/lib.rs"] {
        fs::write(temp.path().join(rel), "x\n").unwrap();
    }

    let mut zero = files_params(&temp);
    zero.max_depth = Some(0);
    assert_error_kind(
        workspace_files(zero).await.expect_err("max_depth=0"),
        "invalid_max_depth",
    );

    let d1 = list_with_depth(&temp, None, WorkspaceEntryType::Any, Some(1), 100).await;
    assert_eq!(entry_paths(&d1), vec!["Cargo.toml", "crates/"]);
    assert_eq!(d1["max_depth"], 1);
    assert_eq!(d1["truncated"], false);

    let d1_files = list_with_depth(&temp, None, WorkspaceEntryType::File, Some(1), 100).await;
    assert_eq!(entry_paths(&d1_files), vec!["Cargo.toml"]);

    let d2 = list_with_depth(&temp, None, WorkspaceEntryType::Any, Some(2), 100).await;
    assert_eq!(
        entry_paths(&d2),
        vec!["Cargo.toml", "crates/", "crates/README.md", "crates/core/"]
    );

    let sub = list_with_depth(&temp, Some("crates"), WorkspaceEntryType::Any, Some(1), 100).await;
    assert_eq!(entry_paths(&sub), vec!["crates/README.md", "crates/core/"]);

    let unlimited = list_with_depth(&temp, None, WorkspaceEntryType::Any, None, 100).await;
    assert!(unlimited.get("max_depth").is_none(), "{unlimited}");
    assert!(entry_paths(&unlimited).contains(&"crates/core/src/lib.rs".to_string()));
}

#[tokio::test]
async fn listing_max_depth_short_circuits_deep_asset_trees_under_bounded_limit() {
    let temp = tempfile::tempdir().unwrap();
    for i in 0..15 {
        let rel = format!("assets/third_party/pack_{i:02}/sub");
        fs::create_dir_all(temp.path().join(rel)).unwrap();
    }
    for rel in ["bin/cli/src", "crates/core/src", "crates/ui/src"] {
        fs::create_dir_all(temp.path().join(rel)).unwrap();
    }

    let drowned = list_with_depth(&temp, None, WorkspaceEntryType::Directory, None, 10).await;
    let paths = entry_paths(&drowned);
    assert_eq!(drowned["truncated"], true);
    assert!(
        paths
            .iter()
            .any(|p| p.starts_with("assets/third_party/pack_"))
    );
    assert!(!paths.contains(&"bin/cli".to_string()) && !paths.contains(&"crates/core".to_string()));

    // Exceed TraversalLimits.max_depth (64) to prove true short-circuiting.
    let deep = (0..70).fold(temp.path().join("assets/third_party/deep"), |p, level| {
        p.join(format!("d{level:02}"))
    });
    fs::create_dir_all(&deep).unwrap();

    let top = list_with_depth(&temp, None, WorkspaceEntryType::Directory, Some(1), 10).await;
    assert_eq!(entry_paths(&top), vec!["assets/", "bin/", "crates/"]);
    assert_eq!(top["total"], 3);
    assert_eq!(top["truncated"], false);

    let two = list_with_depth(&temp, None, WorkspaceEntryType::Directory, Some(2), 10).await;
    assert_eq!(
        entry_paths(&two),
        vec![
            "assets/",
            "bin/",
            "crates/",
            "assets/third_party/",
            "bin/cli/",
            "crates/core/",
            "crates/ui/",
        ]
    );
    assert_eq!(two["truncated"], false);
}

#[tokio::test]
async fn listing_surfaces_excluded_directories_within_scope_and_depth() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("crates/foo/src")).unwrap();
    fs::write(temp.path().join("Cargo.toml"), "[workspace]\n").unwrap();
    fs::write(temp.path().join("crates/foo/src/lib.rs"), "pub fn f() {}\n").unwrap();

    // Workspace with no excluded directories omits `excluded_directories`.
    let clean = list_with_depth(&temp, None, WorkspaceEntryType::Any, Some(1), 100).await;
    assert!(clean.get("excluded_directories").is_none(), "{clean}");

    for rel in [
        ".skeleton/gen.rs",
        ".jj/state",
        ".git/HEAD",
        "target/debug/out.rs",
        ".cache/rust-code-mcp-data/state",
        "crates/foo/target/out.rs",
        "crates/foo/deep/target/out.rs",
    ] {
        let full = temp.path().join(rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, "fn skipped() {}\n").unwrap();
    }
    // Regular file with an excluded name (e.g. git worktree `.git` pointer).
    fs::write(temp.path().join("crates/foo/.git"), "gitdir: ..\n").unwrap();

    // Root `max_depth=1`: excluded dirs stay out of `entries`, `total` matches
    // `entries`, and only depth-1 excluded dirs appear across entry types.
    let expected_root = json!([".git", ".jj", ".skeleton", "target"]);
    for (kind, expected_entries) in [
        (WorkspaceEntryType::Directory, vec![".cache/", "crates/"]),
        (WorkspaceEntryType::File, vec!["Cargo.toml"]),
        (
            WorkspaceEntryType::Any,
            vec![".cache/", "Cargo.toml", "crates/"],
        ),
    ] {
        let res = list_with_depth(&temp, None, kind, Some(1), 100).await;
        assert_eq!(entry_paths(&res), expected_entries, "{kind:?}: {res}");
        assert_eq!(res["total"], expected_entries.len(), "{kind:?}: {res}");
        assert_eq!(res["total_exact"], true, "{kind:?}: {res}");
        assert_eq!(res["excluded_directories"], expected_root, "{kind:?}");
    }

    // Root `max_depth=2` includes depth-2 `.cache/rust-code-mcp-data` only.
    let d2 = list_with_depth(&temp, None, WorkspaceEntryType::Directory, Some(2), 100).await;
    assert_eq!(
        d2["excluded_directories"],
        json!([
            ".cache/rust-code-mcp-data",
            ".git",
            ".jj",
            ".skeleton",
            "target",
        ])
    );

    // Scoped `path` reports only excluded dirs inside that subtree and depth;
    // the regular file `crates/foo/.git` stays out of both lists.
    for (depth, expected) in [
        (Some(1), json!(["crates/foo/target"])),
        (None, json!(["crates/foo/deep/target", "crates/foo/target"])),
    ] {
        let sub = list_with_depth(
            &temp,
            Some("crates/foo"),
            WorkspaceEntryType::Any,
            depth,
            100,
        )
        .await;
        assert!(
            !entry_paths(&sub).contains(&"crates/foo/.git".to_string()),
            "excluded regular file must stay out of entries: {sub}"
        );
        assert_eq!(sub["excluded_directories"], expected, "depth={depth:?}");
    }

    // Direct excluded subdir is refused; source count ignores `.skeleton`.
    let mut nested = files_params(&temp);
    nested.path = Some("crates/foo/target".to_string());
    assert_error_kind(
        workspace_files(nested).await.expect_err("excluded subdir"),
        "excluded_path",
    );
    assert_eq!(count_workspace_rust_source_files(temp.path()).unwrap(), 1);
}

#[tokio::test]
async fn listing_excluded_directories_stops_at_truncated_walk_and_completes_when_exact() {
    let temp = tempfile::tempdir().unwrap();
    for dir in ["a", "b", "target"] {
        fs::create_dir(temp.path().join(dir)).unwrap();
    }

    let mut params = files_params(&temp);
    params.max_depth = Some(1);
    params.limit = 1;

    let page1 = result_json(&workspace_files(params.clone()).await.unwrap());
    assert_eq!(entry_paths(&page1), vec!["a/"]);
    assert_eq!(page1["total_exact"], false);
    assert_eq!(page1["truncated"], true);
    assert!(page1.get("excluded_directories").is_none(), "{page1}");

    params.offset = 1;
    let page2 = result_json(&workspace_files(params).await.unwrap());
    assert_eq!(entry_paths(&page2), vec!["b/"]);
    assert_eq!(page2["total_exact"], true);
    assert_eq!(page2["truncated"], false);
    assert_eq!(page2["excluded_directories"], json!(["target"]));
}

#[tokio::test]
async fn listing_empty_result_omits_paths_in_compact_and_keeps_entries_in_full() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("README.md"), "hi").unwrap();

    let mut compact = files_params(&temp);
    compact.extensions = vec!["rs".to_string()];
    let compact_res = result_json(&workspace_files(compact.clone()).await.unwrap());
    assert_eq!(compact_res["returned"], 0);
    assert!(compact_res.get("paths").is_none(), "{compact_res}");
    assert!(compact_res.get("entries").is_none(), "{compact_res}");
    assert!(compact_res.get("workspace").is_none(), "{compact_res}");

    compact.view = WorkspaceStatusView::Full;
    let full_res = result_json(&workspace_files(compact).await.unwrap());
    assert_eq!(full_res["returned"], 0);
    assert_eq!(full_res["entries"], json!([]));
    assert!(full_res["workspace"].is_string());
    assert!(full_res.get("paths").is_none(), "{full_res}");
}
