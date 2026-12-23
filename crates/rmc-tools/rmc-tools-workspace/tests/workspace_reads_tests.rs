use super::super::test_support::*;
use super::super::*;
use std::fs;

#[tokio::test]
async fn workspace_instructions_and_planning_reads_are_capability_backed() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("src/nested")).unwrap();
    fs::write(temp.path().join("AGENTS.md"), "root rules\n").unwrap();
    fs::write(temp.path().join("src/AGENTS.md"), "src rules\n").unwrap();
    fs::write(temp.path().join("src/nested/AGENTS.md"), "nested rules\n").unwrap();
    fs::write(temp.path().join("src/nested/code.rs"), "fn main() {}\n").unwrap();

    let file = result_json(
        &instructions(instructions_params(&temp, "src/nested/code.rs"))
            .await
            .unwrap(),
    );
    assert_eq!(file["target_exists"], true);
    assert_eq!(file["target_type"], "file");
    assert_eq!(
        file["effective_order"],
        serde_json::json!(["AGENTS.md", "src/AGENTS.md", "src/nested/AGENTS.md"])
    );
    assert_eq!(file["instructions"][0]["depth"], 0);
    assert_eq!(file["instructions"][0]["path"], "AGENTS.md");
    assert_eq!(file["instructions"][0]["directory_scope"], ".");
    assert_eq!(file["instructions"][2]["precedence"], 2);
    assert_eq!(file["instructions"][2]["path"], "src/nested/AGENTS.md");
    assert_eq!(file["instructions"][2]["directory_scope"], "src/nested");
    assert_eq!(file["instructions"][2]["content"], "nested rules\n");

    let directory = result_json(
        &instructions(instructions_params(&temp, "src/nested"))
            .await
            .unwrap(),
    );
    assert_eq!(directory["target_type"], "directory");
    assert_eq!(directory["instruction_count"], 3);
}

#[tokio::test]
async fn instructions_support_nonexistent_final_leaf_and_exclude_sibling_scopes() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("src/sibling")).unwrap();
    fs::write(temp.path().join("AGENTS.md"), "root\n").unwrap();
    fs::write(temp.path().join("src/AGENTS.md"), "src\n").unwrap();
    fs::write(temp.path().join("src/sibling/AGENTS.md"), "sibling\n").unwrap();

    let response = result_json(
        &instructions(instructions_params(&temp, "src/new.rs"))
            .await
            .unwrap(),
    );
    assert_eq!(response["target_exists"], false);
    assert_eq!(response["target_type"], "nonexistent");
    assert_eq!(
        response["effective_order"],
        serde_json::json!(["AGENTS.md", "src/AGENTS.md"])
    );
    assert!(!response.to_string().contains("sibling"));

    let missing_ancestor = instructions(instructions_params(&temp, "missing/child.rs")).await;
    assert!(missing_ancestor.is_err());
}

#[tokio::test]
async fn instructions_allow_an_empty_chain_and_reject_bad_paths_and_excluded_targets() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("src")).unwrap();
    fs::write(temp.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    let empty = result_json(
        &instructions(instructions_params(&temp, "src/lib.rs"))
            .await
            .unwrap(),
    );
    assert_eq!(empty["instruction_count"], 0);
    assert_eq!(empty["total_bytes"], 0);
    assert_eq!(empty["effective_order"], serde_json::json!([]));

    for path in [
        "/absolute",
        "../escape",
        "./src/lib.rs",
        "src//lib.rs",
        "target/new.rs",
        ".git/config",
    ] {
        assert!(
            instructions(instructions_params(&temp, path))
                .await
                .is_err(),
            "accepted {path}"
        );
    }
}

#[tokio::test]
async fn instructions_refuse_oversized_and_invalid_utf8_files_without_truncation() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(
        temp.path().join("AGENTS.md"),
        vec![b'x'; INSTRUCTIONS_FILE_BYTES_MAX as usize + 1],
    )
    .unwrap();
    assert!(
        instructions(instructions_params(&temp, "new.rs"))
            .await
            .is_err()
    );

    fs::write(temp.path().join("AGENTS.md"), [0xff, 0xfe]).unwrap();
    assert!(
        instructions(instructions_params(&temp, "new.rs"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn instructions_refuse_an_aggregate_overflow_without_partial_results() {
    let temp = tempfile::tempdir().unwrap();
    let mut directory = temp.path().to_path_buf();
    fs::write(
        directory.join("AGENTS.md"),
        vec![b'r'; INSTRUCTIONS_FILE_BYTES_MAX as usize],
    )
    .unwrap();
    for component in ["a", "b", "c", "d"] {
        directory.push(component);
        fs::create_dir(&directory).unwrap();
        fs::write(
            directory.join("AGENTS.md"),
            vec![b'x'; INSTRUCTIONS_FILE_BYTES_MAX as usize],
        )
        .unwrap();
    }
    let error = instructions(instructions_params(&temp, "a/b/c/d/new.rs"))
        .await
        .expect_err("aggregate overflow must be a hard refusal");
    assert_eq!(error.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert!(
        error
            .data
            .as_ref()
            .is_some_and(|data| data.to_string().contains("instruction_chain_too_large"))
    );
}

#[tokio::test]
async fn instructions_return_complete_content_hash_and_do_not_modify_files() {
    let temp = tempfile::tempdir().unwrap();
    let content = "complete instructions\nsecond line\n";
    fs::write(temp.path().join("AGENTS.md"), content).unwrap();
    let before = fs::read(temp.path().join("AGENTS.md")).unwrap();
    let response = result_json(
        &instructions(instructions_params(&temp, "future.rs"))
            .await
            .unwrap(),
    );
    assert_eq!(response["instructions"][0]["content"], content);
    assert_eq!(response["instructions"][0]["bytes"], content.len());
    assert_eq!(
        response["instructions"][0]["sha256"],
        sha256_hex(content.as_bytes())
    );
    assert_eq!(response["total_bytes"], content.len());
    assert_eq!(before, fs::read(temp.path().join("AGENTS.md")).unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn instructions_refuse_symlink_targets_ancestors_and_agents_files() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    fs::create_dir_all(temp.path().join("real/sub")).unwrap();
    fs::write(temp.path().join("real/rules"), "rules\n").unwrap();
    symlink(temp.path().join("real"), temp.path().join("linked")).unwrap();
    assert!(
        instructions(instructions_params(&temp, "linked/sub/file.rs"))
            .await
            .is_err()
    );

    symlink(
        temp.path().join("real/rules"),
        temp.path().join("AGENTS.md"),
    )
    .unwrap();
    assert!(
        instructions(instructions_params(&temp, "real/new.rs"))
            .await
            .is_err()
    );

    symlink(
        temp.path().join("real/rules"),
        temp.path().join("target-link"),
    )
    .unwrap();
    assert!(
        instructions(instructions_params(&temp, "target-link"))
            .await
            .is_err()
    );

    assert!(
        instructions(WorkspaceInstructionsParams {
            workspace: "/dev".to_string(),
            target_path: Some("null".to_string()),
        })
        .await
        .is_err(),
        "special-file targets must be refused"
    );
}

/// Bug #1 regression: `workspace_instructions` must execute its filesystem walk on
/// Tokio's blocking pool rather than blocking the async executor thread.
#[tokio::test]
async fn instructions_run_filesystem_walk_on_blocking_pool_thread() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("AGENTS.md"), "root rules\n").unwrap();
    let async_thread = std::thread::current().id();
    {
        *super::LAST_INSTRUCTIONS_THREAD_ID
            .lock()
            .expect("instructions thread id lock") = None;
    }

    let response = result_json(
        &instructions(WorkspaceInstructionsParams {
            workspace: root(&temp),
            target_path: None,
        })
        .await
        .unwrap(),
    );
    assert_eq!(response["instruction_count"], 1);
    let worker_thread = *super::LAST_INSTRUCTIONS_THREAD_ID
        .lock()
        .expect("instructions thread id lock");
    assert!(
        worker_thread.is_some(),
        "sync worker should have recorded its thread id"
    );
    assert_ne!(
        worker_thread,
        Some(async_thread),
        "workspace_instructions must offload its filesystem walk via spawn_blocking"
    );
}

/// Bug #2 regression: calling `workspace_instructions` without `target_path`
/// resolves root `AGENTS.md` for the workspace itself.
#[tokio::test]
async fn instructions_without_target_path_returns_root_agents_md() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("src")).unwrap();
    fs::write(temp.path().join("AGENTS.md"), "root only\n").unwrap();
    fs::write(temp.path().join("src/AGENTS.md"), "nested ignored\n").unwrap();

    let params: WorkspaceInstructionsParams = serde_json::from_value(serde_json::json!({
        "workspace": root(&temp)
    }))
    .expect("target_path is optional on the wire");
    assert!(params.target_path.is_none());

    let response = result_json(&instructions(params).await.unwrap());
    assert_eq!(response["target_path"], "");
    assert_eq!(response["target_exists"], true);
    assert_eq!(response["target_type"], "directory");
    assert_eq!(response["instruction_count"], 1);
    assert_eq!(
        response["effective_order"],
        serde_json::json!(["AGENTS.md"])
    );
    assert_eq!(response["instructions"][0]["content"], "root only\n");
    assert_eq!(response["instructions"][0]["directory_scope"], ".");
    assert!(!response.to_string().contains("nested ignored"));
}

/// Bug #4 regression: `workspace_read` defaults `max_bytes` to 131_072 (128 KiB)
/// and computes `sha256` over `returned_range`.
#[tokio::test]
async fn workspace_read_defaults_max_bytes_to_128_kib_and_hashes_returned_range() {
    let temp = tempfile::tempdir().unwrap();
    let payload = vec![b'a'; 131_072 + 64];
    fs::write(temp.path().join("large.txt"), &payload).unwrap();

    let params: WorkspaceReadParams = serde_json::from_value(serde_json::json!({
        "workspace": root(&temp),
        "path": "large.txt",
        "range": { "mode": "bytes", "offset": 0, "length": payload.len() },
        "view": "full"
    }))
    .expect("max_bytes should default when omitted");
    assert_eq!(params.max_bytes, 131_072);

    let response = result_json(&workspace_read(params).await.unwrap());
    assert_eq!(response["max_bytes"], 131_072);
    assert_eq!(response["returned_bytes"], 131_072);
    assert_eq!(response["truncated"], true);
    assert_eq!(response["hash_scope"], "returned_range");
    assert_eq!(response["sha256"], sha256_hex(&payload[..131_072]));
}

#[tokio::test]
async fn excluded_reads_caps_and_mixed_coordinate_shapes_are_refused() {
    let temp = tempfile::tempdir().unwrap();
    fs::create_dir(temp.path().join("target")).unwrap();
    fs::write(temp.path().join("target/output.txt"), "hidden").unwrap();
    let one_byte = Some(WorkspaceReadRange::Bytes {
        offset: 0,
        length: 1,
    });
    assert!(
        workspace_read(read_params(&temp, "target/output.txt", one_byte.clone(), 1))
            .await
            .is_err()
    );

    let mut list = files_params(&temp);
    list.limit = FILES_LIMIT_MAX + 1;
    assert!(workspace_files(list).await.is_err());
    fs::write(temp.path().join("visible.txt"), "visible").unwrap();
    assert!(
        workspace_read(read_params(
            &temp,
            "visible.txt",
            one_byte,
            READ_BYTES_MAX + 1
        ))
        .await
        .is_err()
    );

    let mixed = serde_json::json!({
        "workspace": root(&temp),
        "path": "visible.txt",
        "range": {
            "mode": "lines",
            "start_line": 1,
            "end_line": 1,
            "offset": 0,
            "length": 1
        },
        "max_bytes": 16
    });
    assert!(
        serde_json::from_value::<WorkspaceReadParams>(mixed).is_err(),
        "coordinate modes must not be mixable"
    );
}

#[tokio::test]
async fn byte_read_pages_at_128_kib_reports_range_hash_and_is_read_only() {
    let temp = tempfile::tempdir().unwrap();
    let bytes = vec![b'x'; 128 * 1024 + 17];
    let path = temp.path().join("blob.txt");
    fs::write(&path, &bytes).unwrap();
    let before = fs::read(&path).unwrap();
    let result = result_json(
        &workspace_read(read_params_full(
            &temp,
            "blob.txt",
            Some(WorkspaceReadRange::Bytes {
                offset: 0,
                length: bytes.len(),
            }),
            128 * 1024,
        ))
        .await
        .unwrap(),
    );
    assert_eq!(result["total_bytes"], bytes.len());
    assert_eq!(result["returned_start"], 0);
    assert_eq!(result["returned_end"], 128 * 1024);
    assert_eq!(result["returned_bytes"], 128 * 1024);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["sha256"], sha256_hex(&bytes[..128 * 1024]));
    assert_eq!(result["hash_scope"], "returned_range");
    assert_eq!(
        before,
        fs::read(&path).unwrap(),
        "read endpoint modified its input"
    );
}

#[tokio::test]
async fn line_coordinates_utf8_policy_caps_and_empty_ranges_are_explicit() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("lines.txt"), "one\ntwo\nthree\n").unwrap();
    fs::write(temp.path().join("binary.dat"), [0xff, b'a']).unwrap();
    let result = result_json(
        &workspace_read(read_params_full(
            &temp,
            "lines.txt",
            Some(WorkspaceReadRange::Lines {
                start_line: 2,
                end_line: 3,
            }),
            5,
        ))
        .await
        .unwrap(),
    );
    assert_eq!(result["coordinate_mode"], "lines");
    assert!(result["total_lines"].is_null());
    assert_eq!(result["returned_start"], 2);
    assert_eq!(result["returned_end"], 3);
    assert_eq!(result["content"], "two\nt");
    assert_eq!(result["truncated"], true);

    let two_bytes = Some(WorkspaceReadRange::Bytes {
        offset: 0,
        length: 2,
    });
    assert!(
        workspace_read(read_params(&temp, "binary.dat", two_bytes.clone(), 2))
            .await
            .is_err()
    );
    let mut lossy_params = read_params_full(&temp, "binary.dat", two_bytes, 2);
    lossy_params.utf8 = WorkspaceUtf8Policy::Lossy;
    let lossy = result_json(&workspace_read(lossy_params).await.unwrap());
    assert_eq!(lossy["utf8_valid"], false);

    for range in [
        WorkspaceReadRange::Bytes {
            offset: 0,
            length: 0,
        },
        WorkspaceReadRange::Lines {
            start_line: 0,
            end_line: 1,
        },
        WorkspaceReadRange::Lines {
            start_line: 3,
            end_line: 2,
        },
    ] {
        assert!(
            workspace_read(read_params(&temp, "lines.txt", Some(range), 128 * 1024))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn huge_line_range_stops_at_requested_end() {
    let temp = tempfile::tempdir().unwrap();
    let mut content = b"first\n".to_vec();
    content.resize(17 * 1024 * 1024, b'x');
    fs::write(temp.path().join("huge.txt"), content).unwrap();

    let result = result_json(
        &workspace_read(read_params_full(
            &temp,
            "huge.txt",
            Some(WorkspaceReadRange::Lines {
                start_line: 1,
                end_line: 1,
            }),
            64,
        ))
        .await
        .unwrap(),
    );
    assert_eq!(result["content"], "first\n");
    assert!(result["total_lines"].is_null());
    assert_eq!(result["hash_scope"], "returned_range");
}

// TM-07: a range that runs past end of file is clamped, not truncated.
#[tokio::test]
async fn line_range_past_end_of_file_is_clamped_not_truncated() {
    let temp = tempfile::tempdir().unwrap();
    let content: String = (1..=11).map(|line| format!("line {line}\n")).collect();
    fs::write(temp.path().join("short.txt"), &content).unwrap();

    let range_1_30 = Some(WorkspaceReadRange::Lines {
        start_line: 1,
        end_line: 30,
    });
    let whole = result_json(
        &workspace_read(read_params_full(
            &temp,
            "short.txt",
            range_1_30.clone(),
            4096,
        ))
        .await
        .unwrap(),
    );
    assert_eq!(whole["content"], content);
    assert_eq!(whole["total_lines"], 11);
    assert_eq!(whole["returned_bytes"], content.len());
    assert_eq!(whole["truncated"], false);
    assert_eq!(whole["range_clamped_to_eof"], true);

    // Same file, byte cap small enough to leave real content out.
    let capped = result_json(
        &workspace_read(read_params_full(&temp, "short.txt", range_1_30, 8))
            .await
            .unwrap(),
    );
    assert_eq!(capped["returned_bytes"], 8);
    assert_eq!(capped["truncated"], true);
    assert_eq!(capped["range_clamped_to_eof"], false);

    // The exact line range is neither truncated nor clamped.
    let exact = result_json(
        &workspace_read(read_params_full(
            &temp,
            "short.txt",
            Some(WorkspaceReadRange::Lines {
                start_line: 1,
                end_line: 11,
            }),
            4096,
        ))
        .await
        .unwrap(),
    );
    assert_eq!(exact["truncated"], false);
    assert_eq!(exact["range_clamped_to_eof"], false);

    // Byte mode agrees: past-EOF length clamps, a short max_bytes truncates.
    let bytes_clamped = result_json(
        &workspace_read(read_params_full(
            &temp,
            "short.txt",
            Some(WorkspaceReadRange::Bytes {
                offset: 0,
                length: content.len() + 1000,
            }),
            4096,
        ))
        .await
        .unwrap(),
    );
    assert_eq!(bytes_clamped["returned_bytes"], content.len());
    assert_eq!(bytes_clamped["truncated"], false);
    assert_eq!(bytes_clamped["range_clamped_to_eof"], true);

    let bytes_truncated = result_json(
        &workspace_read(read_params_full(
            &temp,
            "short.txt",
            Some(WorkspaceReadRange::Bytes {
                offset: 0,
                length: content.len(),
            }),
            8,
        ))
        .await
        .unwrap(),
    );
    assert_eq!(bytes_truncated["truncated"], true);
    assert_eq!(bytes_truncated["range_clamped_to_eof"], false);
}

#[tokio::test]
async fn omitted_range_defaults_to_200_lines_handles_empty_and_preserves_raw_hash() {
    let temp = tempfile::tempdir().unwrap();
    let long: String = (1..=220).map(|n| format!("line {n}\n")).collect();
    let first_200: String = (1..=200).map(|n| format!("line {n}\n")).collect();
    let short: String = (1..=5).map(|n| format!("s{n}\n")).collect();
    fs::write(temp.path().join("long.txt"), &long).unwrap();
    fs::write(temp.path().join("short.txt"), &short).unwrap();
    fs::write(temp.path().join("empty.txt"), "").unwrap();

    // Long file with omitted range returns lines 1..=200 with raw sha256 in view=full.
    let res_long = result_json(
        &workspace_read(read_params_full(&temp, "long.txt", None, 131_072))
            .await
            .unwrap(),
    );
    assert_eq!(res_long["coordinate_mode"], "lines");
    assert_eq!(res_long["returned_start"], 1);
    assert_eq!(res_long["returned_end"], DEFAULT_WORKSPACE_READ_LINES);
    assert_eq!(res_long["returned_bytes"], first_200.len());
    assert_eq!(res_long["content"], first_200);
    assert_eq!(res_long["truncated"], false);
    assert_eq!(res_long["range_clamped_to_eof"], false);
    assert!(res_long.get("line_numbers").is_none());
    assert_eq!(res_long["sha256"], sha256_hex(first_200.as_bytes()));

    // Short file with omitted range does NOT report range_clamped_to_eof.
    let res_short = result_json(
        &workspace_read(read_params_full(&temp, "short.txt", None, 131_072))
            .await
            .unwrap(),
    );
    assert_eq!(res_short["total_lines"], 5);
    assert_eq!(res_short["returned_start"], 1);
    assert_eq!(res_short["returned_end"], 5);
    assert_eq!(res_short["range_clamped_to_eof"], false);

    // Omitted range still respects max_bytes.
    let res_capped = result_json(
        &workspace_read(read_params_full(&temp, "long.txt", None, 12))
            .await
            .unwrap(),
    );
    assert_eq!(res_capped["returned_bytes"], 12);
    assert_eq!(res_capped["truncated"], true);
    assert_eq!(res_capped["range_clamped_to_eof"], false);

    // Omitted range on an empty file returns cleanly; explicit 1..=200 fails.
    let res_empty = result_json(
        &workspace_read(read_params_full(&temp, "empty.txt", None, 131_072))
            .await
            .unwrap(),
    );
    assert_eq!(res_empty["total_bytes"], 0);
    assert_eq!(res_empty["total_lines"], 0);
    assert_eq!(res_empty["returned_start"], 0);
    assert_eq!(res_empty["returned_end"], 0);
    assert_eq!(res_empty["returned_bytes"], 0);
    assert_eq!(res_empty["content"], "");
    assert_eq!(res_empty["truncated"], false);
    assert_eq!(res_empty["range_clamped_to_eof"], false);
    assert_eq!(res_empty["sha256"], sha256_hex(b""));
    assert!(
        workspace_read(read_params(
            &temp,
            "empty.txt",
            Some(WorkspaceReadRange::Lines {
                start_line: 1,
                end_line: DEFAULT_WORKSPACE_READ_LINES,
            }),
            131_072,
        ))
        .await
        .is_err()
    );

    // line_numbers=false emits line_numbers:false in lines mode only.
    let mut raw_lines = read_params_full(&temp, "short.txt", None, 131_072);
    raw_lines.line_numbers = Some(false);
    let res_raw_lines = result_json(&workspace_read(raw_lines).await.unwrap());
    assert_eq!(res_raw_lines["line_numbers"], false);
    assert_eq!(res_raw_lines["sha256"], res_short["sha256"]);

    let mut raw_bytes = read_params_full(
        &temp,
        "short.txt",
        Some(WorkspaceReadRange::Bytes {
            offset: 0,
            length: 4,
        }),
        131_072,
    );
    raw_bytes.line_numbers = Some(false);
    let res_raw_bytes = result_json(&workspace_read(raw_bytes).await.unwrap());
    assert!(res_raw_bytes.get("line_numbers").is_none());
}

#[tokio::test]
async fn compact_read_emits_only_core_fields_and_full_keeps_all_legacy_fields() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join("demo.rs"), "line1\nline2\nline3\n").unwrap();
    let keys = |v: &serde_json::Value| -> Vec<String> {
        let mut out: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        out.sort();
        out
    };
    let read = |params| async { result_json(&workspace_read(params).await.unwrap()) };

    let eof = read(read_params(&temp, "demo.rs", None, 131_072)).await;
    assert_eq!(
        keys(&eof),
        [
            "content",
            "path",
            "returned_end",
            "returned_start",
            "total_lines"
        ]
    );

    let lines_range = |start_line, end_line| {
        Some(WorkspaceReadRange::Lines {
            start_line,
            end_line,
        })
    };
    let partial = read(read_params(&temp, "demo.rs", lines_range(1, 2), 131_072)).await;
    assert_eq!(
        keys(&partial),
        ["content", "path", "returned_end", "returned_start"]
    );

    let clamped = read(read_params(&temp, "demo.rs", lines_range(1, 20), 131_072)).await;
    assert_eq!(clamped["range_clamped_to_eof"], true);
    assert!(clamped.get("truncated").is_none());

    let truncated = read(read_params(&temp, "demo.rs", lines_range(1, 3), 6)).await;
    assert_eq!(truncated["truncated"], true);
    assert!(truncated.get("range_clamped_to_eof").is_none());

    let mut no_nums = read_params(&temp, "demo.rs", None, 131_072);
    no_nums.line_numbers = Some(false);
    assert_eq!(read(no_nums).await["line_numbers"], false);

    let bytes = read(read_params(
        &temp,
        "demo.rs",
        Some(WorkspaceReadRange::Bytes {
            offset: 0,
            length: 5,
        }),
        131_072,
    ))
    .await;
    assert_eq!(
        keys(&bytes),
        [
            "content",
            "coordinate_mode",
            "path",
            "returned_bytes",
            "returned_end",
            "returned_start"
        ]
    );
    assert_eq!(bytes["coordinate_mode"], "bytes");
    assert_eq!(bytes["returned_bytes"], 5);

    let mut full_params = read_params_full(&temp, "demo.rs", None, 131_072);
    full_params.line_numbers = Some(false);
    let full = read(full_params).await;
    assert_eq!(
        keys(&full),
        [
            "content",
            "coordinate_mode",
            "file_device",
            "file_inode",
            "hash_scope",
            "line_numbers",
            "max_bytes",
            "path",
            "range_clamped_to_eof",
            "returned_bytes",
            "returned_end",
            "returned_start",
            "sha256",
            "total_bytes",
            "total_lines",
            "truncated",
            "utf8_policy",
            "utf8_valid",
            "workspace",
        ]
    );
    assert_eq!(full["truncated"], false);
    assert_eq!(full["range_clamped_to_eof"], false);
}
