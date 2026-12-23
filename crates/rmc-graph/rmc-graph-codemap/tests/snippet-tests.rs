use rmc_workspace_fs::WorkspaceRoot;

use super::*;
use crate::test_support::test_tempdir;

fn pos(src: &str, needle: &str) -> u32 {
    src.find(needle).unwrap() as u32
}

fn whole(src: &str) -> String {
    slice_snippet(src, 0, src.len() as u32).expect("non-empty snippet")
}

#[test]
fn slice_snippet_clamps_short_items_same_line_and_crlf() {
    let lf = concat!(
        "pub fn one() {}\n/// doc\npub fn next() {}\nimpl Foo {\n    pub fn three() {\n",
        "        42\n    }\n    /// doc\n}\npub fn first() {} pub fn second() {}\n",
    );
    let second = pos(lf, "pub fn second");
    let three = (pos(lf, "pub fn three"), pos(lf, "    /// doc") - 1);
    for (s, e, want) in [
        (0, 15, "pub fn one() {}"),
        (three.0, three.1, "    pub fn three() {\n        42\n    }"),
        (pos(lf, "pub fn first"), second - 1, "pub fn first() {}"),
        (second, lf.len() as u32, "pub fn second() {}"),
    ] {
        assert_eq!(slice_snippet(lf, s, e).as_deref(), Some(want));
    }
    let crlf = "fn p() {}\r\n    pub fn w() {\r\n        1\r\n    }\r\n    /// doc\r\n";
    let got = slice_snippet(crlf, pos(crlf, "pub fn w"), pos(crlf, "    /// doc"));
    assert_eq!(got.as_deref(), Some("    pub fn w() {\n        1\n    }"));
}

#[test]
fn slice_snippet_caps_utf8_and_degenerate_spans() {
    let lines = whole("fn f() {\r\n  1;\r\n  2;\r\n  3;\r\n  4;\r\n  5;\r\n}\r\n");
    assert_eq!(lines.lines().count(), 5);
    assert!(lines.ends_with("4;") && !lines.contains("5;") && !lines.contains('\r'));

    let wide = format!("fn w() {{ \"{}\"; }}", "x".repeat(390));
    assert_eq!(whole(&wide).len(), 400);
    // Byte 400 splits `\r\n` between byte 399 (`\r`) and byte 400 (`\n`).
    let split = whole(&format!("a\r\n{}\r\nb\r\n", "x".repeat(396)));
    assert!(!split.contains('\r') && split.len() == 398);
    // Byte 400 splits 2-byte `é` (bytes 399..401).
    assert_eq!(whole(&format!("{}é!\n", "a".repeat(399))).len(), 399);

    let u = "🦀 fn café() { /* 🦀 */ }\n";
    let (len, c2) = (u.len() as u32, u.rfind('🦀').unwrap() as u32);
    for (s, e, want) in [
        (2, len, Some("🦀 fn café() { /* 🦀 */ }")),
        (pos(u, "é") + 1, len, Some("é() { /* 🦀 */ }")),
        (0, c2 + 2, Some("🦀 fn café() { /*")),
        (0, u32::MAX, Some("🦀 fn café() { /* 🦀 */ }")),
        (0, 0, None),
        (9, 4, None),
        (c2, c2 + 2, None),
        (c2 + 1, c2 + 3, None),
        (len, len + 5, None),
        (len + 5, len + 10, None),
    ] {
        assert_eq!(slice_snippet(u, s, e).as_deref(), want, "span ({s}, {e})");
    }
    assert_eq!(slice_snippet("   \r\n   ", 0, 8), None);
}

#[test]
fn extract_snippet_caches_positive_negative_and_rejects_traversal() {
    let dir = test_tempdir("snippet");
    let lib = dir.path().join("lib.rs");
    std::fs::write(&lib, "pub fn ok() {}\n").expect("write lib.rs");
    let ws = WorkspaceRoot::open(dir.path()).unwrap().handle();
    let mut cache = HashMap::new();

    let first = extract_snippet(&ws, "lib.rs", 0, 14, &mut cache);
    std::fs::remove_file(&lib).expect("remove lib.rs");
    let cached = extract_snippet(&ws, "lib.rs", 0, 14, &mut cache);
    assert_eq!(first.as_deref(), Some("pub fn ok() {}"));
    assert_eq!(cached, first);

    for bad in ["missing.rs", "../escape.rs", "/etc/passwd"] {
        assert_eq!(extract_snippet(&ws, bad, 0, 5, &mut cache), None, "{bad}");
        assert_eq!(cache.get(bad), Some(&None), "negative-cached {bad}");
    }
    std::fs::write(dir.path().join("missing.rs"), "pub fn late() {}\n").expect("write late");
    assert_eq!(extract_snippet(&ws, "missing.rs", 0, 16, &mut cache), None);
}
