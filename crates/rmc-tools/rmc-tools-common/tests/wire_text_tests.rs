use super::*;
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::json;

fn texts(result: &CallToolResult) -> Vec<String> {
    result
        .content
        .iter()
        .map(|content| content.as_text().expect("text block").text.clone())
        .collect()
}

#[test]
fn json_is_indented_with_two_spaces_and_short_arrays_stay_on_one_line() {
    let text = render_json(&json!({
        "data": {"kinds": ["lib", "test"], "rows": [{"file": "src/lib.rs"}]},
        "v": 2,
    }));
    assert!(
        text.starts_with("{\n  \"data\": {\n    \"kinds\": [\"lib\", \"test\"],"),
        "{text}"
    );
    assert!(
        text.contains("\n    \"rows\": [\n      {\n        \"file\": \"src/lib.rs\"\n"),
        "{text}"
    );
    assert!(text.ends_with("\n  \"v\": 2\n}"), "{text}");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).expect("json")["v"],
        2
    );
}

#[test]
fn a_body_text_is_a_block_of_its_own_with_a_header_line() {
    let source = "fn data_dir() -> PathBuf {\n    \"x\".into()\n}";
    let blocks = render_blocks(
        json!({
            "data": {"body": {
                "file": "crates/config/src/paths.rs",
                "line_start": 68,
                "line_end": 70,
                "lines_page": {"has_more": false, "returned": 3, "total": 3},
                "text": source,
            }},
            "v": 2,
        }),
        0,
    );
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[1],
        format!("// crates/config/src/paths.rs:68-70\n{source}")
    );
    let json: serde_json::Value = serde_json::from_str(&blocks[0]).expect("json");
    assert_eq!(json["data"]["body"]["text_block"], 1);
    assert!(json["data"]["body"].get("text").is_none(), "{}", blocks[0]);
    assert_eq!(json["data"]["body"]["line_start"], 68);
    assert!(
        !blocks[0].contains("\\n"),
        "no escaped source in the JSON: {}",
        blocks[0]
    );
}

#[test]
fn several_bodies_take_blocks_in_document_order_after_the_base() {
    let blocks = render_blocks(
        json!({
            "data": {"body": {"file": "b.rs", "line_start": 2, "text": "two"}},
            "steps": [
                {"body": {"file": "a.rs", "line_start": 1, "line_end": 1, "text": "one"}},
                {"body": {"file": "c.rs", "text": "three"}},
            ],
        }),
        3,
    );
    assert_eq!(blocks.len(), 4);
    let json: serde_json::Value = serde_json::from_str(&blocks[0]).expect("json");
    let index = |pointer: &str| json.pointer(pointer).and_then(serde_json::Value::as_u64);
    // The JSON block is index 3 of the result, so its source blocks are 4, 5 and 6.
    assert_eq!(index("/data/body/text_block"), Some(4));
    assert_eq!(index("/steps/0/body/text_block"), Some(5));
    assert_eq!(index("/steps/1/body/text_block"), Some(6));
    assert_eq!(blocks[1], "// b.rs:2-2\ntwo");
    assert_eq!(blocks[2], "// a.rs:1-1\none");
    assert_eq!(blocks[3], "// c.rs\nthree");
}

fn read_payload(
    mode: &str,
    range: (u64, u64),
    line_numbers: Option<bool>,
    content: &str,
) -> serde_json::Value {
    let mut obj = json!({
        "path": "src/lib.rs",
        "coordinate_mode": mode,
        "returned_start": range.0,
        "returned_end": range.1,
        "content": content,
    });
    if let Some(enabled) = line_numbers {
        obj["line_numbers"] = json!(enabled);
    }
    obj
}

#[test]
fn a_read_content_is_a_block_named_by_its_lines_or_bytes() {
    let lines = render_blocks(read_payload("lines", (3, 5), None, "line 3\n\nline 5"), 0);
    assert_eq!(lines[1], "// src/lib.rs:3-5\n3: line 3\n4: \n5: line 5");
    let json: serde_json::Value = serde_json::from_str(&lines[0]).expect("json");
    assert_eq!(json["content_block"], 1);
    assert!(json.get("content").is_none());

    let raw_lines = render_blocks(read_payload("lines", (3, 4), Some(false), "a\nb\n"), 0);
    assert_eq!(raw_lines[1], "// src/lib.rs:3-4\na\nb\n");

    let bytes = render_blocks(read_payload("bytes", (10, 14), Some(true), "abcd"), 0);
    assert_eq!(bytes[1], "// src/lib.rs, bytes 10-14\nabcd");

    let instructions = render_blocks(
        json!({"instructions": [{"path": "AGENTS.md", "content": "# Rules\n- one\n"}]}),
        0,
    );
    assert_eq!(instructions[1], "// AGENTS.md\n# Rules\n- one\n");
}

#[test]
fn an_empty_text_and_a_text_without_a_file_stay_in_the_json() {
    let value = json!({
        "body": {"file": "a.rs", "text": ""},
        "other": {"body": {"text": "no file"}},
        "row": {"path": "a.rs", "coordinate_mode": "lines", "returned_start": 0, "content": ""},
    });
    let blocks = render_blocks(value.clone(), 0);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&blocks[0]).expect("json"),
        value
    );
}

#[test]
fn a_result_is_written_by_the_rule_and_writing_it_again_changes_nothing() {
    let result = CallToolResult::success(vec![
        ContentBlock::text(
            r#"{"data":{"body":{"file":"a.rs","line_start":1,"line_end":2,"text":"x\ny"}},"span":[1,2]}"#,
        ),
        ContentBlock::text("plain text stays"),
        ContentBlock::text(r#"{"caveat":"second json block"}"#),
    ]);
    let once = render_result(result);
    let blocks = texts(&once);
    assert_eq!(blocks.len(), 4);
    assert!(blocks[0].contains("\"text_block\": 1"), "{}", blocks[0]);
    assert!(blocks[0].contains("\"span\": [1, 2]"), "{}", blocks[0]);
    assert_eq!(blocks[1], "// a.rs:1-2\nx\ny");
    assert_eq!(blocks[2], "plain text stays");
    assert_eq!(blocks[3], "{\n  \"caveat\": \"second json block\"\n}");
    let twice = render_result(once.clone());
    assert_eq!(texts(&twice), blocks);
}

#[test]
fn the_sent_length_is_the_length_of_every_block() {
    let value = json!({"body": {"file": "a.rs", "text": "fn a() {}"}, "n": [1, 2, 3]});
    let blocks = render_blocks(value.clone(), 0);
    assert_eq!(
        sent_len(&value),
        blocks.iter().map(String::len).sum::<usize>()
    );
}

#[test]
fn finalize_json_result_stamps_converged_token_cost_across_blocks_and_kept_nulls() {
    let check = |raw: &str, kept: &[&[&str]], expected_blocks: usize| {
        let finalized = finalize_json_result_with_token_cost(
            CallToolResult::success(vec![ContentBlock::text(raw)]),
            kept,
        );
        let blocks = texts(&finalized);
        assert_eq!(blocks.len(), expected_blocks);
        let total: usize = blocks.iter().map(String::len).sum();
        let parsed: serde_json::Value = serde_json::from_str(&blocks[0]).expect("json");
        assert_eq!(
            parsed["token_cost"].as_u64(),
            Some(total.div_ceil(4) as u64)
        );
        assert_eq!(texts(&render_result(finalized)), blocks);
        (parsed, blocks)
    };

    let (single, _) = check(
        r#"{"status":"ok","drop_me":null,"provider_usage":{"cost":null,"tokens":null},"schema":{"default":null}}"#,
        &[&["provider_usage", "cost"], &["schema"]],
        1,
    );
    assert!(single.get("drop_me").is_none());
    assert!(single["provider_usage"]["cost"].is_null());
    assert!(single["provider_usage"].get("tokens").is_none());
    assert!(
        single["schema"]
            .as_object()
            .unwrap()
            .contains_key("default")
    );

    let (multi, multi_blocks) = check(
        r#"{"path":"src/lib.rs","coordinate_mode":"lines","returned_start":1,"returned_end":2,"content":"fn a() {}\nfn b() {}\n","note":null}"#,
        &[],
        2,
    );
    assert_eq!(multi["content_block"], 1);
    assert!(multi.get("note").is_none());
    assert_eq!(
        multi_blocks[1],
        "// src/lib.rs:1-2\n1: fn a() {}\n2: fn b() {}\n"
    );
}

#[test]
fn outline_block_lifts_non_empty_outline_and_preserves_codemap_all() {
    let outline_text = "// === src/lib.rs (2 lines) ===\npub fn demo() { ... } // #L1-L2";
    let blocks = render_blocks(
        json!({
            "v": 2,
            "data": { "outline": outline_text, "candidates": [] },
        }),
        0,
    );
    assert_eq!(blocks.len(), 2);
    let parsed: serde_json::Value = serde_json::from_str(&blocks[0]).expect("json");
    assert_eq!(parsed["data"]["outline_block"], 1);
    assert!(parsed["data"].get("outline").is_none());
    assert_eq!(blocks[1], outline_text);

    // Empty outline, build_codemap(format="all"), and unrelated objects stay in JSON.
    let empty_blocks = render_blocks(json!({ "data": { "outline": "", "candidates": [] } }), 0);
    assert_eq!(empty_blocks.len(), 1);
    let codemap_all = render_blocks(
        json!({ "json": {}, "mermaid": "flowchart LR", "outline": "* demo::entry" }),
        0,
    );
    assert_eq!(codemap_all.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&codemap_all[0]).unwrap()["outline"],
        "* demo::entry"
    );
    let unrelated = render_blocks(json!({ "meta": { "outline": "keep me" } }), 0);
    assert_eq!(unrelated.len(), 1);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&unrelated[0]).unwrap()["meta"]["outline"],
        "keep me"
    );
}

#[test]
fn compact_reads_and_paths_block_lift_correctly_and_reject_non_files() {
    // Compact lines-mode reads (EOF or partial before EOF) keep `N: `; line_numbers=false and
    // bytes mode stay raw with the right header.
    for (payload, expected) in [
        (
            json!({"path": "a.rs", "total_lines": 5, "returned_start": 2, "returned_end": 3, "content": "a\nb\n"}),
            "// a.rs:2-3\n2: a\n3: b\n",
        ),
        (
            json!({"path": "a.rs", "returned_start": 2, "returned_end": 3, "content": "a\nb\n"}),
            "// a.rs:2-3\n2: a\n3: b\n",
        ),
        (
            json!({"path": "a.rs", "returned_start": 2, "returned_end": 3, "line_numbers": false, "content": "a\nb\n"}),
            "// a.rs:2-3\na\nb\n",
        ),
        (
            json!({"path": "a.rs", "coordinate_mode": "bytes", "returned_start": 0, "returned_end": 4, "returned_bytes": 4, "content": "abcd"}),
            "// a.rs, bytes 0-4\nabcd",
        ),
    ] {
        let blocks = render_blocks(payload, 0);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1], expected);
    }

    // Compact workspace(files) lifts non-empty `paths` string and converges `token_cost`.
    let finalized = finalize_json_result_with_token_cost(
        CallToolResult::success(vec![ContentBlock::text(
            r#"{"start_path":"","total_exact":true,"returned":2,"paths":"Cargo.toml\nsrc/"}"#,
        )]),
        &[],
    );
    let blocks = texts(&finalized);
    assert_eq!(blocks.len(), 2);
    let parsed: serde_json::Value = serde_json::from_str(&blocks[0]).expect("json");
    assert_eq!(parsed["paths_block"], 1);
    assert!(parsed.get("paths").is_none());
    assert_eq!(blocks[1], "Cargo.toml\nsrc/");
    let total: usize = blocks.iter().map(String::len).sum();
    assert_eq!(
        parsed["token_cost"].as_u64(),
        Some(total.div_ceil(4) as u64)
    );
    assert_eq!(texts(&render_result(finalized)), blocks);

    // Empty `paths`, array `paths`, missing files markers, or search/full objects stay in JSON.
    for untouched in [
        json!({"start_path": "", "total_exact": true, "returned": 0, "paths": ""}),
        json!({"start_path": "", "total_exact": true, "returned": 1, "paths": ["a.rs"]}),
        json!({"start_path": "", "paths": "keep"}),
        json!({"start_path": "", "total_exact": true, "returned": 1, "matches": [], "paths": "keep"}),
        json!({"start_path": "", "total_exact": true, "returned": 1, "entries": [], "paths": "keep"}),
        json!({"meta": {"paths": "keep"}}),
    ] {
        let rendered = render_blocks(untouched.clone(), 0);
        assert_eq!(rendered.len(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&rendered[0]).unwrap(),
            untouched
        );
    }
}
