use super::*;
use crate::observe::test_support::*;
use crate::observe::{ObserveRequest, observe};

#[tokio::test]
async fn show_body_cursor_pages_synthetic_snapshot_without_source_writes() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let source_before = std::fs::read(temp.path().join("src/lib.rs")).expect("fixture source");

    let first = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(
            paged_show_body(directory.clone(), callee_target(), None, Some(0), Some(1)),
            &runtime,
        )
        .await,
    );
    assert_eq!(first["page"]["list"], "body_lines");
    // `callee` starts at file line 5: the body range is in file lines, `offset` in body lines (omitted when 0).
    assert_eq!(first["page"].get("offset"), None);
    assert_eq!(first["body"]["line_start"], 5);
    assert_eq!(first["body"]["line_end"], 5);
    assert_eq!(first["page"]["returned"], 1);
    assert_eq!(first["page"]["has_more"], true);
    let cursor = first["page"]["next_cursor"]
        .as_str()
        .expect("next cursor")
        .to_string();

    let second = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(
            paged_show_body(
                directory,
                NavigationTargetParams::default(),
                Some(cursor),
                None,
                None,
            ),
            &runtime,
        )
        .await,
    );
    assert_eq!(second["body"]["line_start"], 6);
    assert_eq!(second["page"]["offset"], 1);
    assert_eq!(second["page"]["returned"], 1);
    assert_eq!(
        std::fs::read(temp.path().join("src/lib.rs")).expect("source after reads"),
        source_before,
        "observe pagination must not write source files"
    );
}

#[tokio::test]
async fn show_body_cursor_refuses_tampering_and_all_freshness_drift_channels() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let first = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(
            paged_show_body(directory.clone(), callee_target(), None, None, Some(1)),
            &runtime,
        )
        .await,
    );
    let cursor = first["page"]["next_cursor"].as_str().unwrap().to_string();

    let mut tampered = cursor.clone();
    tampered.push('0');
    let error = observe(
        paged_show_body(
            directory.clone(),
            NavigationTargetParams::default(),
            Some(tampered),
            None,
            None,
        ),
        &runtime,
    )
    .await
    .expect_err("tampered cursor");
    assert!(error.message.contains("malformed") || error.message.contains("checksum"));

    let mut payload = decode_body_cursor(&cursor).expect("decode cursor");
    payload.graph_binding = "different-graph".to_string();
    let drifted = encode_body_cursor(&payload).expect("encode drift cursor");
    let error = observe(
        paged_show_body(
            directory.clone(),
            NavigationTargetParams::default(),
            Some(drifted),
            None,
            None,
        ),
        &runtime,
    )
    .await
    .expect_err("freshness drift");
    assert!(error.message.contains("graph_snapshot"), "{error:?}");

    std::fs::write(temp.path().join("src/lib.rs"), "out of band drift\n")
        .expect("drift fixture file");
    let error = observe(
        paged_show_body(
            directory,
            NavigationTargetParams::default(),
            Some(cursor),
            None,
            None,
        ),
        &runtime,
    )
    .await
    .expect_err("file drift");
    assert!(error.message.contains("file_content"), "{error:?}");
    let data = error.data.expect("cursor error data");
    assert_eq!(data["cause"], "file_changed");
    assert_eq!(data["fix"]["arguments"]["request"]["lens"], "show_body");
}

/// Output-7 step 16b: the cursor codec is URL-safe base64 with no padding, and a stale graph
/// binding names its cause from the graph parts that the cursor carries.
#[test]
fn cursor_codec_is_base64url_and_stale_bindings_name_their_cause() {
    for len in 0..10usize {
        let bytes: Vec<u8> = (0..len).map(|index| (index * 37 + 250) as u8).collect();
        let text = base64url_encode(&bytes);
        assert!(
            text.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "{text}"
        );
        assert_eq!(base64url_decode(&text).as_deref(), Some(bytes.as_slice()));
    }
    assert_eq!(base64url_decode("A"), None);
    assert_eq!(base64url_decode("A*"), None);

    let graph = |fingerprint: &str| GraphParts {
        fingerprint: fingerprint.to_string(),
    };
    assert_eq!(
        graph_stale_cause(&graph(""), &graph("ab")).0,
        "graph_changed"
    );
    assert_eq!(
        graph_stale_cause(&graph("ab"), &graph("ab")).0,
        "graph_rebuilt"
    );
    assert_eq!(
        graph_stale_cause(&graph("ab"), &graph("cd")).0,
        "source_changed"
    );
}

/// Output-7 step 16b: a cursor of the earlier v1 format is stale, with a ready request that is
/// read from its payload.
#[test]
fn an_old_format_cursor_is_stale_with_a_next_step() {
    let payload =
        br#"{"version":1,"target":{"qualified_name":"a::b","file":null},"line_limit":10}"#;
    let cursor = format!("show-body-v1.{}.0000", hex_encode(payload));
    let error = reject_old_cursor(&cursor, "show_body", "/workspace").expect_err("old cursor");
    let data = error.data.expect("cursor error data");
    assert_eq!(data["kind"], "cursor_stale");
    assert_eq!(data["cause"], "cursor_format_old");
    let args = &data["fix"]["arguments"];
    assert_eq!(args["workspace"], "/workspace");
    let params = &args["request"]["params"];
    assert!(params.get("directory").is_none());
    assert_eq!(params["qualified_name"], "a::b");
    assert_eq!(params["line_limit"], 10);
    assert!(params.get("file").is_none());
    assert!(reject_old_cursor("show-body-v2.x.y", "show_body", "/workspace").is_ok());
}

#[test]
fn show_body_cursor_controls_reject_conflicts_and_invalid_caps() {
    let mut conflict = match paged_show_body(
        "/tmp/ws".to_string(),
        callee_target(),
        Some("cursor".to_string()),
        Some(0),
        None,
    )
    .request
    {
        ObserveRequest::ShowBody(params) => params,
        _ => unreachable!(),
    };
    assert!(parse_body_page_request("/tmp/ws", &mut conflict).is_err());

    for limit in [0, MAX_BODY_PAGE_LINES + 1] {
        let mut params = match paged_show_body(
            "/tmp/ws".to_string(),
            callee_target(),
            None,
            Some(0),
            Some(limit),
        )
        .request
        {
            ObserveRequest::ShowBody(params) => params,
            _ => unreachable!(),
        };
        assert!(parse_body_page_request("/tmp/ws", &mut params).is_err());
    }

    let mut defaults = match paged_show_body(
        "/tmp/ws".to_string(),
        callee_target(),
        None,
        Some(0),
        None,
    )
    .request
    {
        ObserveRequest::ShowBody(params) => params,
        _ => unreachable!(),
    };
    assert!(matches!(
        parse_body_page_request("/tmp/ws", &mut defaults).expect("default page"),
        BodyPageRequest::Initial {
            offset: 0,
            limit: DEFAULT_BODY_PAGE_LINES,
            ..
        }
    ));
}

/// A real cursor, not a rewritten payload, binds the old published graph. A real republish
/// makes that continuation stale while a newly minted cursor still pages the unchanged source.
#[tokio::test]
async fn show_body_cursor_is_stale_after_a_real_republish_and_fresh_pages_work() {
    let runtime = crate::test_support::test_runtime();
    let temp = tempfile::tempdir().expect("tempdir");
    let _cleanup = persist_synthetic_observe_fixture(temp.path());
    let directory = temp.path().display().to_string();
    let source_before = std::fs::read(temp.path().join("src/lib.rs")).unwrap();
    let first = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(
            paged_show_body(directory.clone(), callee_target(), None, Some(0), Some(1)),
            &runtime,
        )
        .await,
    );
    let old_cursor = first["page"]["next_cursor"].as_str().unwrap().to_string();
    let old_binding = decode_body_cursor(&old_cursor).unwrap().graph_binding;

    let workspace = runtime.admit_workspace(temp.path()).unwrap();
    let guard = runtime
        .workspace_locks()
        .lock_exclusive_root(&workspace, temp.path())
        .await;
    let (republish_runtime, republish_path) = (runtime.clone(), temp.path().to_path_buf());
    let (guard, _republished) = guard
        .run_blocking(move |guard| {
            let cleanup = persist_synthetic_observe_fixture_with(
                &republish_path,
                |model| {
                    model.bindings.pop();
                },
                false,
            );
            republish_runtime
                .notify_snapshot_republished_root(guard.workspace_root(), guard)
                .unwrap();
            cleanup
        })
        .await
        .expect("republish task");
    drop(guard);
    assert_eq!(
        std::fs::read(temp.path().join("src/lib.rs")).unwrap(),
        source_before,
        "graph drift only, not source drift"
    );

    let error = observe(
        paged_show_body(
            directory.clone(),
            NavigationTargetParams::default(),
            Some(old_cursor),
            None,
            None,
        ),
        &runtime,
    )
    .await
    .expect_err("the old continuation must be stale");
    let data = error.data.expect("cursor error data");
    assert_eq!(data["kind"], "cursor_stale");
    assert_eq!(data["channel"], "graph_snapshot");
    // The source did not change, so the cause is a republished graph (output-7 step 16b).
    assert_eq!(data["cause"], "graph_rebuilt", "{data}");
    let fresh = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(
            paged_show_body(directory.clone(), callee_target(), None, Some(0), Some(1)),
            &runtime,
        )
        .await,
    );
    let new_cursor = fresh["page"]["next_cursor"].as_str().unwrap().to_string();
    assert_ne!(
        decode_body_cursor(&new_cursor).unwrap().graph_binding,
        old_binding
    );
    assert_eq!(fresh["page"]["returned"], 1);
    let continuation = rmc_tools_test_support::on_point_fixture::v2_flat_json(
        observe(
            paged_show_body(
                directory,
                NavigationTargetParams::default(),
                Some(new_cursor),
                None,
                None,
            ),
            &runtime,
        )
        .await,
    );
    assert_eq!(continuation["body"]["line_start"], 6);
    assert_eq!(continuation["page"]["returned"], 1);
}

/// End-to-end tests of `show_body` and its cursor on the on-point fixture (slice 0c part 2 of
/// `.docs/discover-observe-on-point-proposal.md`).
mod on_point {
    use crate::observe::test_support::{on_point_next_page, on_point_observe};
    use serde_json::{Value, json};

    const DRIVE_STREAMING: &str = "agent::turn::streaming::drive_streaming";

    /// A cursor of the v1 format: `show-body-v1.<hex of the JSON payload>`.
    fn v1_cursor(payload: &Value) -> String {
        let hex: String = payload
            .to_string()
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("show-body-v1.{hex}")
    }

    fn has_target(params: &Value) -> bool {
        ["qualified_name", "node_id", "file"]
            .iter()
            .any(|key| params[*key].is_string())
    }

    #[tokio::test]
    async fn positive_a_v1_cursor_with_a_target_gets_a_working_next_step() {
        let cursor =
            v1_cursor(&json!({ "target": { "qualified_name": "config::paths::data_dir" } }));
        let refused =
            on_point_observe(json!({ "lens": "show_body", "params": { "cursor": cursor } })).await;
        assert_eq!(
            refused["error"]["data"]["kind"], "cursor_stale",
            "{refused:#}"
        );
        let step = &refused["error"]["data"]["fix"]["arguments"]["request"];
        assert!(has_target(&step["params"]), "{refused:#}");
        let next = on_point_observe(step.clone()).await;
        assert!(next["error"].is_null(), "{next:#}");
    }

    #[tokio::test]
    async fn defect_14_i_2_a_cursor_of_another_lens_says_so() {
        let body = on_point_observe(json!({
            "lens": "show_body", "params": { "qualified_name": DRIVE_STREAMING, "line_limit": 5 }
        }))
        .await;
        let response = on_point_next_page(&body, "show_callers", json!({})).await;
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(!message.contains("checksum mismatch"), "{response:#}");
        assert!(
            message.contains("show_body"),
            "names the lens that made it: {response:#}"
        );
    }

    #[tokio::test]
    async fn defect_14_i_4_the_stale_cursor_next_step_works() {
        // The reviewed v1 cursor holds an empty payload.
        let response = on_point_observe(json!({
            "lens": "show_body", "params": { "cursor": "show-body-v1.7b7d" }
        }))
        .await;
        let error = &response["error"];
        assert_eq!(error["code"], -32602, "{response:#}");
        let step = &error["data"]["fix"];
        if step.is_null() {
            let message = error["message"].as_str().unwrap_or_default();
            assert!(
                !message.contains("next_step"),
                "no next step to point at: {response:#}"
            );
        } else {
            let request = &step["arguments"]["request"];
            assert!(
                has_target(&request["params"]),
                "a next step with a target: {response:#}"
            );
            let next = on_point_observe(request.clone()).await;
            assert!(next["error"].is_null(), "the next step works: {next:#}");
        }
    }

    /// On-point slice 1 (proposal 7.7.8, defect `0a 11-4`): an offset at or past the last body
    /// line is refused with the valid range, not answered with an inverted line range.
    #[tokio::test]
    async fn defect_0a_11_4_an_offset_past_the_body_end_is_refused_with_the_range() {
        let response = on_point_observe(json!({
            "lens": "show_body",
            "params": { "qualified_name": DRIVE_STREAMING, "line_offset": 44, "line_limit": 5 }
        }))
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response:#}");
        assert_eq!(
            response["error"]["data"]["kind"], "line_offset_out_of_range",
            "{response:#}"
        );
        assert!(
            response["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("0 to 43")),
            "{response:#}"
        );
        // The last line is a page of its own.
        let last = on_point_observe(json!({
            "lens": "show_body",
            "params": { "qualified_name": DRIVE_STREAMING, "line_offset": 43, "line_limit": 5 }
        }))
        .await;
        assert_eq!(last["body"]["lines_page"]["offset"], 43, "{last:#}");
        assert_eq!(last["body"]["lines_page"]["returned"], 1, "{last:#}");
        assert_eq!(last["body"]["lines_page"]["total"], 44, "{last:#}");
        assert_eq!(last["body"]["lines_page"]["has_more"], false, "{last:#}");
        assert!(last["body"].get("whole").is_some(), "{last:#}");
        assert_eq!(last["page"]["has_more"], false, "{last:#}");
    }

    /// On-point slice 1 (proposal 7.6.1): the cursor of a cut `overview` body returns the rest.
    #[tokio::test]
    async fn positive_the_cursor_of_an_overview_body_returns_the_rest() {
        let first = on_point_observe(json!({
            "lens": "show_body", "params": { "qualified_name": DRIVE_STREAMING, "detail": "overview" }
        }))
        .await;
        assert_eq!(first["body"]["lines_page"]["returned"], 32, "{first:#}");
        assert_eq!(first["body"]["lines_page"]["has_more"], true, "{first:#}");
        assert!(
            first["body"]["lines_page"].get("offset").is_none(),
            "{first:#}"
        );
        let rest = on_point_next_page(&first, "show_body", json!({})).await;
        assert!(rest["error"].is_null(), "{rest:#}");
        assert_eq!(rest["page"]["offset"], 32, "{rest:#}");
        assert_eq!(rest["page"]["has_more"], false, "{rest:#}");
        assert_eq!(rest["body"]["lines_page"]["offset"], 32, "{rest:#}");
        assert_eq!(rest["body"]["lines_page"]["returned"], 12, "{rest:#}");
        assert_eq!(rest["body"]["lines_page"]["total"], 44, "{rest:#}");
        assert_eq!(rest["body"]["lines_page"]["has_more"], false, "{rest:#}");
        assert!(rest["body"].get("whole").is_some(), "{rest:#}");
    }

    /// On-point slice 5b (defect `0a 11-1`): the body of an indented item keeps the indentation
    /// of its first line, like the lines after it, and `bytes` starts at that line's start.
    #[tokio::test]
    async fn defect_0a_11_1_an_indented_body_keeps_its_first_line_indentation() {
        // paths.rs:25 is `    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {`.
        let response = on_point_observe(json!({
            "lens": "show_body",
            "params": { "qualified_name": "config::paths::<DataDirError as std::fmt::Display>::fmt" }
        }))
        .await;
        assert!(response["error"].is_null(), "{response:#}");
        let body = &response["body"];
        let text = body["text"].as_str().unwrap_or_default();
        assert!(text.starts_with("    fn fmt("), "{text:?}");
        assert!(text.ends_with("    }"), "{text:?}");
        assert_eq!(body["line_start"], 25, "{body:#}");
        // On-point slice 6c (changed on purpose, "byte spans only on node rows"): the body block
        // gives its lines and no byte span; the lines name the text, from its first line.
        assert!(body.get("bytes").is_none(), "{body:#}");
        let lines =
            body["line_end"].as_u64().unwrap_or(0) + 1 - body["line_start"].as_u64().unwrap_or(0);
        assert_eq!(
            lines as usize,
            text.lines().count(),
            "the lines name the text: {body:#}"
        );
        // An item at column 0 is unchanged.
        let flat = on_point_observe(json!({
            "lens": "show_body", "params": { "qualified_name": "config::paths::data_dir" }
        }))
        .await;
        assert!(
            flat["body"]["text"].as_str().is_some_and(
                |text| text.starts_with("/// The directory") || text.starts_with("pub fn")
            ),
            "{flat:#}"
        );
    }

    #[tokio::test]
    async fn defect_11_i_4_an_overview_body_past_32_lines_gives_a_cursor() {
        // drive_streaming has 44 lines.
        let response = on_point_observe(json!({
            "lens": "show_body", "params": { "qualified_name": DRIVE_STREAMING, "detail": "overview" }
        }))
        .await;
        let body = &response["body"];
        assert_eq!(body["lines_page"]["total"], 44, "{response:#}");
        if body["lines_page"]["has_more"] == true {
            let cursor = response.pointer("/page/next_cursor").is_some();
            let step = response.to_string().contains("next_step");
            assert!(cursor || step, "a cursor or a next step: {response:#}");
        }
    }

    /// On-point slice 2 (proposal 8.1): on a stale snapshot, `show_body` serves the body of an
    /// unchanged file with the `stale_answer` marker, and refuses the body of a changed file with
    /// its reason (`body_file_changed`).
    #[tokio::test]
    async fn positive_show_body_on_a_stale_snapshot_serves_unchanged_files_and_names_a_changed_one()
    {
        use crate::observe::test_support::on_point_observe_in;
        use rmc_tools_test_support::on_point_fixture::{OnPoint, off_runtime};
        let fixture = off_runtime(|| OnPoint::build("stale-body"));
        fixture
            .runtime()
            .set_auto_build_wait_for_test(Some(std::time::Duration::ZERO));
        let body = |name: &str| json!({ "lens": "show_body", "params": { "qualified_name": name, "allow_stale_snapshot": true } });

        // Another file of the crate changes: the body of `data_dir` (paths.rs) is unchanged.
        let other = "crates/config/src/tools.rs";
        fixture.write(
            other,
            &format!("{}\n// An edit after the build.\n", fixture.read(other)),
        );
        let served = on_point_observe_in(&fixture, body("config::paths::data_dir")).await;
        assert!(served["error"].is_null(), "{served:#}");
        assert!(
            served.to_string().contains("pub fn data_dir"),
            "the body text: {served:#}"
        );
        let marker = served["diagnostics"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["kind"] == "stale_answer"))
            .unwrap_or_else(|| panic!("the stale marker: {served:#}"));
        assert_eq!(marker["changed_files"], json!([other]), "{marker:#}");

        // The body's own file changes: the text no longer fits the span; it is refused.
        let own = "crates/config/src/paths.rs";
        fixture.write(own, &format!("// A line before.\n{}", fixture.read(own)));
        let refused = on_point_observe_in(&fixture, body("config::paths::data_dir")).await;
        assert_eq!(
            refused["status"],
            json!({ "answered": false, "complete": false, "exhaustive": false }),
            "{refused:#}"
        );
        assert_eq!(
            refused["diagnostics"][0]["kind"], "body_file_changed",
            "{refused:#}"
        );
        assert_eq!(refused["diagnostics"][0]["file"], own, "{refused:#}");
        assert_eq!(
            refused["setup_action"]["arguments"]["action"], "prepare",
            "{refused:#}"
        );
        assert!(
            fixture
                .runtime()
                .wait_for_background_build(
                    &fixture.workspace(),
                    std::time::Duration::from_secs(300)
                )
                .await
        );
    }

    #[tokio::test]
    async fn show_body_line_limit_conflict_reports_line_limit_not_unsent_line_offset() {
        let only_limit = on_point_observe(json!({
            "lens": "show_body",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "line_limit": 5,
                "body_line_limit": 10
            }
        }))
        .await;
        assert_eq!(
            only_limit["error"]["data"]["kind"], "pagination_controls_conflict",
            "{only_limit:#}"
        );
        assert_eq!(
            only_limit["error"]["data"]["field"], "request.params.line_limit",
            "must point at sent line_limit, not unsent line_offset: {only_limit:#}"
        );

        let with_offset = on_point_observe(json!({
            "lens": "show_body",
            "params": {
                "qualified_name": "config::paths::data_dir",
                "line_offset": 0,
                "body_line_limit": 10
            }
        }))
        .await;
        assert_eq!(
            with_offset["error"]["data"]["kind"], "pagination_controls_conflict",
            "{with_offset:#}"
        );
        assert_eq!(
            with_offset["error"]["data"]["field"], "request.params.line_offset",
            "{with_offset:#}"
        );
    }
}
