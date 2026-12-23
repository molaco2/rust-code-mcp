use serde_json::json;

use super::{format_diagnostics, present};
use crate::render::{OutputMode, RenderOpts};
use crate::state::{Extracted, PageContinuation, RefTarget};

fn opts(is_tty: bool, color: bool) -> RenderOpts {
    RenderOpts {
        mode: OutputMode::Content,
        is_tty,
        quiet: false,
        verbose: false,
        color,
    }
}

#[test]
fn primitives_render_text_block_numbered_rows_and_no_color() {
    let ext = Extracted {
        text_block: Some("1: fn main() {}".into()),
        ..Extracted::default()
    };
    let text = present("workspace", &json!({}), &ext, &opts(true, false));
    assert!(text.starts_with("1: fn main() {}"));

    let rows_ext = Extracted {
        rows: vec![RefTarget {
            qualified_name: Some("rmc::run".into()),
            file: Some("src/run.rs".into()),
            line_start: Some(10),
            line_end: Some(20),
            section: Some("callers".into()),
            ..RefTarget::default()
        }],
        next_page: Some(PageContinuation::ObserveCursor {
            lens: "show_callers".into(),
            cursor: "c1".into(),
        }),
        ..Extracted::default()
    };
    let plain = present("observe", &json!({}), &rows_ext, &opts(true, false));
    assert!(!plain.contains("\x1b["));
    assert!(plain.contains("[callers]"));
    assert!(plain.contains("@1"));
    assert!(plain.contains("next: rmc observe --next"));

    let colored = present("observe", &json!({}), &rows_ext, &opts(true, true));
    assert!(colored.contains("\x1b[1;36m"));
}

#[test]
fn stale_and_graph_refusal_emit_warnings_and_index_free_hint() {
    let ext = Extracted {
        stale: true,
        diagnostics: vec!["read_freshness_refusal: pending_or_interrupted".into()],
        ..Extracted::default()
    };
    let raw = json!({ "content": [{ "type": "text", "text": "{}" }] });
    let rendered = present("discover", &raw, &ext, &opts(true, false));
    assert!(rendered.contains("stale snapshot"));
    assert!(rendered.contains("rmc workspace files|read|search"));
    assert!(format_diagnostics(&ext, false).contains("read_freshness_refusal"));
}
