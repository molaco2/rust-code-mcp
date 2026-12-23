use super::super::test_support::*;
use super::super::*;
use std::fs;

#[tokio::test]
async fn search_literal_escapes_regex_syntax_and_reports_coordinates() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("code.rs"), "zero\nα a.b[c] omega\n").unwrap();

    let result = result_json(
        &workspace_search(search_params(&temp, "a.b[c]"))
            .await
            .unwrap(),
    );
    assert_eq!(result["status"], "full");
    assert_eq!(result["total_matches"], 1);
    assert_eq!(result["matches"][0]["path"], "code.rs");
    assert_eq!(result["matches"][0]["line"], 2);
    assert_eq!(result["matches"][0]["column"], 3);
    assert_eq!(result["matches"][0]["byte_start"], 8);
    assert_eq!(result["matches"][0]["byte_end"], 14);
    assert!(
        result["matches"][0]["preview"]
            .as_str()
            .unwrap()
            .contains("a.b[c]")
    );
}

#[tokio::test]
async fn search_regex_case_filters_and_deterministic_match_pagination() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("src")).unwrap();
    fs::create_dir(temp.path().join("notes")).unwrap();
    fs::write(temp.path().join("src/b.rs"), "Needle needle").unwrap();
    fs::write(temp.path().join("src/a.rs"), "NEEDLE xx needle").unwrap();
    fs::write(temp.path().join("notes/a.md"), "needle").unwrap();

    let mut params = search_params(&temp, "needle|NEEDLE");
    params.mode = WorkspaceSearchMode::Regex;
    params.case_sensitive = false;
    params.extensions = vec!["RS".to_string()];
    params.path_contains = Some("src/".to_string());
    params.offset = 1;
    params.limit = 2;
    let result = result_json(&workspace_search(params).await.unwrap());
    assert_eq!(result["status"], "paged");
    assert_eq!(result["total_exact"], false);
    assert_eq!(result["total_matches"], 4);
    assert_eq!(result["returned"], 2);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["matches"][0]["path"], "src/a.rs");
    assert_eq!(result["matches"][0]["byte_start"], 10);
    assert_eq!(result["matches"][1]["path"], "src/b.rs");
    assert_eq!(result["matches"][1]["byte_start"], 0);

    let mut sensitive = search_params(&temp, "needle");
    sensitive.mode = WorkspaceSearchMode::Regex;
    sensitive.path = Some("src/a.rs".to_string());
    let sensitive = result_json(&workspace_search(sensitive).await.unwrap());
    assert_eq!(sensitive["total_matches"], 1);
    assert_eq!(sensitive["matches"][0]["byte_start"], 10);
}

#[tokio::test]
async fn search_skips_excluded_symlink_and_binary_files_without_mutating_inputs() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("target")).unwrap();
    fs::write(temp.path().join("visible.txt"), "needle").unwrap();
    fs::write(
        temp.path().join("binary.dat"),
        [0xff, b'n', b'e', b'e', b'd', b'l', b'e'],
    )
    .unwrap();
    fs::write(temp.path().join("target/hidden.txt"), "needle").unwrap();
    let before = fs::read(temp.path().join("visible.txt")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        temp.path().join("visible.txt"),
        temp.path().join("linked.txt"),
    )
    .unwrap();

    let result = result_json(
        &workspace_search(search_params(&temp, "needle"))
            .await
            .unwrap(),
    );
    assert_eq!(result["total_matches"], 1);
    assert_eq!(result["matches"][0]["path"], "visible.txt");
    assert_eq!(result["skipped_binary_files"], 1);
    assert!(!result.to_string().contains("hidden.txt"));
    assert!(!result.to_string().contains("linked.txt"));
    assert_eq!(before, fs::read(temp.path().join("visible.txt")).unwrap());
}

#[tokio::test]
async fn search_work_caps_are_distinct_from_output_pagination() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("a.txt"), "x x x").unwrap();
    fs::write(temp.path().join("b.txt"), "x").unwrap();

    let mut output_capped = search_params(&temp, "x");
    output_capped.limit = 1;
    let output = result_json(&workspace_search(output_capped).await.unwrap());
    assert_eq!(output["status"], "paged");
    assert_eq!(output["work_capped"], false);
    assert_eq!(output["page_complete"], true);
    assert_eq!(output["truncated"], true);
    assert_eq!(output["total_matches"], 2);

    let mut work_capped = search_params(&temp, "x");
    work_capped.max_files = 1;
    work_capped.limit = 100;
    let work = result_json(&workspace_search(work_capped).await.unwrap());
    assert_eq!(work["status"], "capped");
    assert_eq!(work["work_capped"], true);
    assert_eq!(work["truncated"], true);
    assert_eq!(work["scanned_files"], 1);
    assert_eq!(work["skipped_files"], 1);

    let mut per_file = search_params(&temp, "x");
    per_file.max_file_bytes = 1;
    let work = result_json(&workspace_search(per_file).await.unwrap());
    assert_eq!(work["status"], "capped");
    assert_eq!(work["skipped_oversized_files"], 1);

    let mut total_bytes = search_params(&temp, "x");
    total_bytes.max_total_bytes = 1;
    let work = result_json(&workspace_search(total_bytes).await.unwrap());
    assert_eq!(work["status"], "capped");
    assert_eq!(work["skipped_total_bytes_files"], 1);
}

#[tokio::test]
async fn search_rejects_invalid_regex_empty_patterns_and_invalid_caps() {
    let temp = tempfile::tempdir().unwrap();
    for query in ["", "(", ".*"] {
        let mut params = search_params(&temp, query);
        params.mode = WorkspaceSearchMode::Regex;
        assert!(
            workspace_search(params).await.is_err(),
            "accepted {query:?}"
        );
    }

    let mut oversized = search_params(&temp, &"x".repeat(SEARCH_QUERY_BYTES_MAX + 1));
    oversized.mode = WorkspaceSearchMode::Regex;
    assert!(workspace_search(oversized).await.is_err());

    let mut invalid_caps = search_params(&temp, "x");
    invalid_caps.max_files = 0;
    assert!(workspace_search(invalid_caps).await.is_err());
    let mut invalid_caps = search_params(&temp, "x");
    invalid_caps.max_total_bytes = SEARCH_TOTAL_BYTES_MAX + 1;
    assert!(workspace_search(invalid_caps).await.is_err());
    let mut invalid_caps = search_params(&temp, "x");
    invalid_caps.max_file_bytes = SEARCH_FILE_BYTES_MAX + 1;
    assert!(workspace_search(invalid_caps).await.is_err());
    let mut invalid_caps = search_params(&temp, "x");
    invalid_caps.limit = SEARCH_LIMIT_MAX + 1;
    assert!(workspace_search(invalid_caps).await.is_err());
    let mut invalid_caps = search_params(&temp, "x");
    invalid_caps.preview_bytes = SEARCH_PREVIEW_BYTES_MAX + 1;
    assert!(workspace_search(invalid_caps).await.is_err());
}

#[tokio::test]
async fn issue_41_default_search_limit_is_25_and_explicit_limit_opts_in() {
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/test-data");
    fs::create_dir_all(&base).unwrap();
    let temp = tempfile::Builder::new()
        .prefix("issue41-ws-search-")
        .tempdir_in(&base)
        .unwrap();
    let ws = temp.path().display().to_string();

    let lines: String = (1..=40)
        .map(|i| {
            format!(
                "pub fn needle_handler_{i:02}(input: &str) -> usize {{ input.len() + {i} }} // padding to exercise 160-byte preview slice\n"
            )
        })
        .collect();
    fs::write(temp.path().join("dense.rs"), lines).unwrap();

    // Omitted `limit` uses the lean default of 25 matches and keeps token cost <= 4,000.
    let default_params: WorkspaceSearchParams = serde_json::from_value(serde_json::json!({
        "workspace": ws,
        "query": "needle_handler_",
    }))
    .unwrap();
    assert_eq!(default_params.limit, 25);
    let page1_call = workspace_search(default_params).await.unwrap();
    let page1_bytes = page1_call.content[0].as_text().unwrap().text.len();
    let page1 = result_json(&page1_call);
    assert_eq!(page1["status"], "paged");
    assert_eq!(page1["limit"], 25);
    assert_eq!(page1["returned"], 25);
    assert_eq!(page1["truncated"], true);
    assert!(
        page1_bytes.div_ceil(4) <= 4_000,
        "default 25-match search page must stay <= 4,000 tokens, got {} ({} B)",
        page1_bytes.div_ceil(4),
        page1_bytes,
    );

    // Continuation via `offset: 25` fetches the remaining 15 matches.
    let page2_params: WorkspaceSearchParams = serde_json::from_value(serde_json::json!({
        "workspace": ws,
        "query": "needle_handler_",
        "offset": 25,
    }))
    .unwrap();
    let page2 = result_json(&workspace_search(page2_params).await.unwrap());
    assert_eq!(page2["status"], "full");
    assert_eq!(page2["returned"], 15);
    assert_eq!(page2["truncated"], false);

    // Explicit opt-in `limit: 40` returns all 40 matches in one call.
    let opt_in_params: WorkspaceSearchParams = serde_json::from_value(serde_json::json!({
        "workspace": ws,
        "query": "needle_handler_",
        "limit": 40,
    }))
    .unwrap();
    let opt_in = result_json(&workspace_search(opt_in_params).await.unwrap());
    assert_eq!(opt_in["status"], "full");
    assert_eq!(opt_in["limit"], 40);
    assert_eq!(opt_in["returned"], 40);
    assert_eq!(opt_in["truncated"], false);
}
