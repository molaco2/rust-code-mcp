use super::*;

fn compact(value: &serde_json::Value) -> String {
    let pretty = serde_json::to_string_pretty(value).expect("pretty");
    let compacted = compact_short_arrays_in_text(&pretty).unwrap_or(pretty);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&compacted).expect("valid JSON"),
        *value,
        "the layout changes, the value does not: {compacted}"
    );
    compacted
}

#[test]
fn a_byte_span_and_a_short_string_list_are_on_one_line() {
    let value = serde_json::json!({
        "data": {
            "candidates": [{"file": "src/lib.rs", "line_end": 7, "line_start": 3, "span": [94, 288]}],
            "namespaces": ["type", "value"],
            "flags": [true, false, null, -1.5],
        }
    });
    let text = compact(&value);
    assert!(text.contains("\"span\": [94, 288]"), "{text}");
    assert!(text.contains("\"namespaces\": [\"type\", \"value\"]"), "{text}");
    assert!(text.contains("\"flags\": [true, false, null, -1.5]"), "{text}");
    // The list of objects keeps one object on each line.
    assert!(text.contains("\"candidates\": [\n"), "{text}");
}

#[test]
fn a_long_or_nested_array_keeps_its_lines() {
    let long: Vec<String> = (0..5)
        .map(|index| format!("a-long-string-item-number-{index}"))
        .collect();
    let value = serde_json::json!({
        "many": (0..9).collect::<Vec<u32>>(),
        "long": long,
        "nested": [[1, 2], [3, 4]],
        "empty": [],
    });
    let text = compact(&value);
    assert!(text.contains("\"many\": [\n"), "more than 8 items: {text}");
    assert!(text.contains("\"long\": [\n"), "a line over 100 bytes: {text}");
    // The outer array has array items, so it keeps its lines; its short items are joined.
    assert!(text.contains("\"nested\": [\n"), "{text}");
    assert!(text.contains("[1, 2],"), "{text}");
    assert!(text.contains("\"empty\": []"), "{text}");
}

#[test]
fn a_string_with_brackets_and_commas_stays_one_item() {
    let value = serde_json::json!({"text": ["a [b], c", "d\"e", "f\ng"], "key[": "x["});
    let text = compact(&value);
    assert!(text.contains(r#""text": ["a [b], c", "d\"e", "f\ng"]"#), "{text}");
}

#[test]
fn a_text_that_is_not_indented_json_is_not_rewritten() {
    assert_eq!(compact_short_arrays_in_text("plain text\n[1,\n2]"), None);
    assert_eq!(compact_short_arrays_in_text(r#"{"span":[1,2]}"#), None);
    assert_eq!(compact_short_arrays_in_text("{\n  \"a\": 1\n}"), None);
}
