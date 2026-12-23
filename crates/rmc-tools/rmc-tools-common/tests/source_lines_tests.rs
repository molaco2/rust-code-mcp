use super::*;
use serde_json::json;

/// The byte offsets at which the lines of `text` start, as the snapshot's line table gives them.
fn line_starts(text: &str) -> Arc<Vec<u32>> {
    let mut starts = vec![0];
    starts.extend(
        text.bytes()
            .enumerate()
            .filter(|&(_, byte)| byte == b'\n')
            .map(|(index, _)| index as u32 + 1),
    );
    Arc::new(starts)
}

const TEXT: &str = "fn a() {}\n// é ü ✓\nfn b() {\n    1\n}\n";

fn locator(text: &'static str) -> LineLocator<'static> {
    LineLocator::with_source(move |file| (file == "src/lib.rs").then(|| line_starts(text)))
}

/// On-point slice 6b: a gap row with lines drops its byte span; a gap row without lines (a file
/// with no checked table) and a row that is no gap keep theirs.
#[test]
fn a_gap_row_with_lines_drops_its_byte_span() {
    let mut value = json!({
        "gaps": [
            { "file": "src/a.rs", "byte_start": 4, "byte_end": 9, "line_start": 1, "line_end": 2 },
            { "file": "src/b.rs", "byte_start": 4, "byte_end": 9 },
        ],
        "candidates": [{ "file": "src/a.rs", "byte_start": 4, "byte_end": 9, "line_start": 1, "line_end": 2 }],
    });
    assert_eq!(drop_non_node_spans(&mut value), 1);
    assert!(value["gaps"][0].get("byte_start").is_none(), "{value:#}");
    assert!(value["gaps"][0].get("byte_end").is_none(), "{value:#}");
    assert_eq!(value["gaps"][0]["line_start"], 1);
    assert_eq!(value["gaps"][1]["byte_start"], 4, "{value:#}");
    assert_eq!(value["candidates"][0]["byte_start"], 4, "{value:#}");
}

/// On-point slice 6c (proposal 12, "byte spans only on node rows"): a located object that is no
/// node row (a module's `declared_at`, a fact's `origins`, a `show_body` block) drops its byte
/// span once it has its lines, and keeps `file`, `line_start` and `line_end`. Every node row (a
/// row, a focal node, a neighbour's `loc`, a cluster pair) and an object with no lines keep it.
#[test]
fn only_a_node_row_keeps_its_byte_span() {
    let mut value = json!({
        "focal_node": {
            "file": "src/lib.rs", "byte_start": 0, "byte_end": 40, "line_start": 1, "line_end": 3,
            "declared_at": { "file": "src/lib.rs", "byte_start": 4, "byte_end": 9, "line_start": 2, "line_end": 2 },
            "semantic_facts": { "origins": [
                { "file": "src/lib.rs", "byte_start": 4, "byte_end": 9, "line_start": 2, "line_end": 2 },
                { "file": "src/other.rs", "byte_start": 4, "byte_end": 9 },
            ] },
        },
        "body": {
            "file": "src/lib.rs", "text": "fn a() {}", "line_start": 1, "line_end": 1,
            "byte_start": 0, "byte_end": 9,
            "whole": { "line_start": 1, "line_end": 3, "byte_start": 0, "byte_end": 40 },
        },
        "neighbors": [{ "loc": { "file": "src/lib.rs", "byte_start": 0, "byte_end": 9, "line_start": 1, "line_end": 1 } }],
        "summary": { "mode_metadata": { "best_below_threshold": {
            "a": { "file": "src/lib.rs", "byte_start": 0, "byte_end": 9, "line_start": 1, "line_end": 1 },
        } } },
    });
    assert_eq!(drop_non_node_spans(&mut value), 4, "{value:#}");
    let declared_at = &value["focal_node"]["declared_at"];
    assert_eq!(
        declared_at,
        &json!({ "file": "src/lib.rs", "line_start": 2, "line_end": 2 })
    );
    let origins = &value["focal_node"]["semantic_facts"]["origins"];
    assert!(origins[0].get("byte_start").is_none(), "{value:#}");
    assert_eq!(origins[0]["line_end"], 2);
    assert_eq!(origins[1]["byte_start"], 4, "no lines: the span stays");
    let body = &value["body"];
    assert!(
        body.get("byte_start").is_none()
            && body.get("byte_end").is_none()
            && body["whole"].get("byte_start").is_none()
            && body["whole"].get("byte_end").is_none(),
        "{body:#}"
    );
    assert_eq!(
        (
            body["line_start"].clone(),
            body["whole"]["line_end"].clone()
        ),
        (json!(1), json!(3))
    );
    // The node rows keep their spans.
    assert_eq!(value["focal_node"]["byte_start"], 0, "{value:#}");
    assert_eq!(value["neighbors"][0]["loc"]["byte_start"], 0, "{value:#}");
    assert_eq!(
        value["summary"]["mode_metadata"]["best_below_threshold"]["a"]["byte_start"], 0,
        "{value:#}"
    );
}

#[test]
fn a_byte_span_gives_its_first_and_last_line() {
    let table = line_starts(TEXT);
    assert_eq!(line_range(&table, 0, 9), Some((1, 1)));
    assert_eq!(line_range(&table, 0, 10), Some((1, 1)));
    assert_eq!(line_range(&table, 10, 10), Some((2, 2)));
    assert_eq!(line_range(&table, 9, 8), None);
    assert_eq!(line_range(&[], 0, 1), None);
}

#[test]
fn lines_count_bytes_on_a_multi_byte_utf8_line() {
    let table = line_starts(TEXT);
    let fn_b = TEXT.find("fn b").expect("fn b") as u32;
    assert_eq!(fn_b, 23, "the multi-byte line is 13 bytes long");
    let end = TEXT.len() as u32 - 1;
    assert_eq!(line_range(&table, fn_b, end), Some((3, 5)));
}

#[test]
fn a_span_at_the_end_of_the_file_is_on_the_last_line() {
    let table = line_starts(TEXT);
    let len = TEXT.len() as u32;
    assert_eq!(line_range(&table, len - 2, len), Some((5, 5)));
    let text = "fn a() {}\nfn b() {}";
    let table = line_starts(text);
    assert_eq!(line_range(&table, 10, text.len() as u32), Some((2, 2)));
}

#[test]
fn every_object_with_a_file_and_a_byte_span_gets_lines() {
    let fn_b = TEXT.find("fn b").expect("fn b") as u64;
    let mut value = json!({
        "candidates": [
            {"file": "src/lib.rs", "byte_start": 0, "byte_end": 9, "qualified_name": "a"},
            {"file": "src/lib.rs", "byte_start": fn_b, "byte_end": fn_b + 8},
        ],
        "gaps": [{"file": "src/lib.rs", "byte_start": 10, "byte_end": 22, "reason": "generated_macro"}],
        "callees": [{"file": "src/lib.rs", "byte_start": fn_b, "byte_end": fn_b + 4}],
        "body": {"file": "src/lib.rs", "line_start": 7, "line_end": 9, "byte_start": 0, "byte_end": 9},
        "no_file": {"byte_start": 0, "byte_end": 9},
    });
    let annotated = locator(TEXT).annotate(&mut value);
    assert_eq!(annotated, 4, "{value:#}");
    assert_eq!(value["candidates"][0]["line_start"], 1);
    assert_eq!(value["candidates"][0]["line_end"], 1);
    assert_eq!(
        value["candidates"][0]["byte_start"], 0,
        "the byte span stays"
    );
    assert_eq!(value["candidates"][0]["byte_end"], 9, "the byte span stays");
    assert_eq!(value["candidates"][1]["line_start"], 3);
    assert_eq!(value["gaps"][0]["line_start"], 2);
    assert_eq!(value["gaps"][0]["line_end"], 2);
    assert_eq!(value["callees"][0]["line_start"], 3);
    // An object that already gives its lines keeps them.
    assert_eq!(value["body"]["line_start"], 7);
    assert!(value["no_file"].get("line_start").is_none());
}

/// On-point slice 4b: an object of a macro expansion file moves to the macro's workspace call site,
/// with `generated: true`, and then gets the lines of the call; a workspace file stays, and an
/// expansion with no known call site keeps its path (each expansion is looked up one time).
#[test]
fn an_expansion_file_moves_to_its_call_site_before_its_lines() {
    let derived = "__rmc_expansion/0f2f.rs";
    let mut lookups = 0;
    let mut sites = ExpansionSites::with_source(|file| {
        lookups += 1;
        (file == derived).then(|| ("src/lib.rs".to_string(), 10, 22))
    });
    let mut value = json!({
        "candidates": [
            {"file": derived, "byte_start": 0, "byte_end": 68, "qualified_name": "demo::<A as core::fmt::Debug>::fmt"},
            {"file": derived, "byte_start": 0, "byte_end": 68},
            {"file": "src/lib.rs", "byte_start": 0, "byte_end": 9},
            {"file": "__rmc_expansion/unknown.rs", "byte_start": 0, "byte_end": 4},
        ],
    });
    assert_eq!(sites.relocate(&mut value), 2, "{value:#}");
    drop(sites);
    assert_eq!(lookups, 2, "one lookup for each expansion file");
    let moved = &value["candidates"][0];
    assert_eq!(moved["file"], "src/lib.rs");
    assert_eq!(moved["byte_start"], 10);
    assert_eq!(moved["byte_end"], 22);
    assert_eq!(moved["generated"], true);
    assert_eq!(value["candidates"][1]["byte_start"], 10);
    assert_eq!(value["candidates"][1]["byte_end"], 22);
    assert!(value["candidates"][2].get("generated").is_none());
    assert_eq!(value["candidates"][3]["file"], "__rmc_expansion/unknown.rs");
    assert_eq!(locator(TEXT).annotate(&mut value), 3);
    assert_eq!(value["candidates"][0]["line_start"], 2);
    assert!(is_expansion_path(derived) && !is_expansion_path("src/lib.rs"));
}

#[test]
fn a_file_with_no_checked_table_gets_no_line() {
    let mut value = json!({"file": "src/other.rs", "byte_start": 0, "byte_end": 9});
    assert_eq!(locator(TEXT).annotate(&mut value), 0);
    assert_eq!(
        value,
        json!({"file": "src/other.rs", "byte_start": 0, "byte_end": 9})
    );
}

#[test]
fn each_file_is_read_one_time() {
    let mut reads = 0usize;
    let mut locator = LineLocator::with_source(|_| {
        reads += 1;
        Some(line_starts(TEXT))
    });
    let mut value = json!([
        {"file": "src/lib.rs", "byte_start": 0, "byte_end": 9},
        {"file": "src/lib.rs", "byte_start": 10, "byte_end": 12},
        {"file": "src/lib.rs", "byte_start": 23, "byte_end": 30},
    ]);
    assert_eq!(locator.annotate(&mut value), 3);
    drop(locator);
    assert_eq!(reads, 1);
}
