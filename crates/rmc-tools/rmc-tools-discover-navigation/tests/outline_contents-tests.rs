use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;
use serde_json::{Value, json};

use crate::discover::navigation::list_contents_in_snapshot;
use crate::discover::{DiscoverDiagnostic, DiscoverResponse};
use crate::params::ListContentsParams;
use crate::response::ListPage;

fn meta(resp: &DiscoverResponse) -> &Value {
    resp.summary
        .as_ref()
        .and_then(|s| s.mode_metadata.as_ref())
        .expect("mode_metadata")
}

fn has_notice(resp: &DiscoverResponse, want: &str) -> bool {
    resp.diagnostics.iter().any(|d| {
        matches!(
            d,
            DiscoverDiagnostic::RequestNotice { field, notice: "not_applied", .. } if field == want
        )
    })
}

#[test]
fn dispatches_targets_filters_notices_truncation_and_parse_fallback() {
    let fx = DeclarationsFixture::with_files(
        "outline-contents",
        &[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"demo\"]\nresolver = \"2\"\n",
            ),
            (
                "demo/Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            (
                "demo/src/lib.rs",
                "pub mod sub;\n#[path = \"custom/alt.rs\"]\npub mod alt;\n#[cfg(test)]\nmod unit_t;\ninclude!(\"empty_inc.rs\");\npub struct Root { pub a: u8, priv_b: u8 }\nimpl Root { pub fn open(&self) -> u8 { self.a } fn hidden(&self) {} }\n#[test]\nfn root_test() {}\n",
            ),
            (
                "demo/src/sub.rs",
                "pub mod leaf;\npub enum Mode { Fast, Slow(u32) }\nfn sub_priv() {}\n",
            ),
            ("demo/src/sub/leaf.rs", "pub const DEPTH_TWO: usize = 2;\n"),
            ("demo/src/custom/alt.rs", "pub fn via_path_attr() {}\n"),
            ("demo/src/unit_t.rs", "#[test]\nfn out_of_line_test() {}\n"),
            ("demo/src/empty_inc.rs", ""),
        ],
    );
    let dir = fx.root().display().to_string();
    let run = |body: Value| {
        let params: ListContentsParams = serde_json::from_value(body).expect("params");
        let page = ListPage {
            offset: 0,
            limit: 20,
            summary: false,
        };
        list_contents_in_snapshot(&dir, &fx.snapshot, params, page, false)
    };
    let outline = |target: Value, mut extra: Value| {
        extra["target"] = target;
        extra["format"] = json!("outline");
        let resp = run(extra).expect("outline ok");
        let text = resp.outline.clone().unwrap_or_default();
        (resp, text)
    };
    let qn = |name: &str| json!({ "qualified_name": name });
    let fp = |path: &str| json!({ "file": path });

    let cases: &[(Value, Value, &[&str], &[&str])] = &[
        (
            qn("demo"),
            json!({}),
            &["// === demo/src/lib.rs"],
            &["sub.rs", "root_test"],
        ),
        (
            qn("demo"),
            json!({ "recursive": true, "max_depth": 1, "pub_only": true }),
            &["sub.rs", "custom/alt.rs", "via_path_attr", "priv_b: u8"],
            &["leaf.rs", "unit_t.rs", "fn hidden", "fn sub_priv"],
        ),
        (
            qn("demo"),
            json!({ "recursive": true, "include_tests": true }),
            &["sub/leaf.rs", "unit_t.rs", "fn root_test()"],
            &[],
        ),
        (qn("demo::sub"), json!({}), &["pub enum Mode"], &[]),
        (
            fp("demo/src/empty_inc.rs"),
            json!({}),
            &["// === demo/src/empty_inc.rs (0 lines) ==="],
            &[],
        ),
    ];
    for (target, extra, present, absent) in cases {
        let (resp, text) = outline(target.clone(), extra.clone());
        assert!(resp.candidates.is_empty() && meta(&resp)["format"] == "outline");
        for needle in *present {
            assert!(text.contains(needle), "missing `{needle}`:\n{text}");
        }
        for needle in *absent {
            assert!(!text.contains(needle), "unexpected `{needle}`:\n{text}");
        }
    }

    // Item target resolves to its enclosing file; max_bytes=0 is refused fail-closed.
    let (item, item_text) = outline(qn("demo::Root"), json!({}));
    assert_eq!(meta(&item)["resolution"], "item_enclosing_file");
    assert!(item_text.contains("pub struct Root"));
    let zero =
        run(json!({ "target": qn("demo"), "format": "outline", "max_bytes": 0 })).unwrap_err();
    assert_eq!(zero.data.unwrap()["kind"], "value_out_of_range");

    // Unapplied notices on outline (`item_kinds`/`include_modules`) and rows (`max_bytes`).
    let (notices, _) = outline(
        qn("demo"),
        json!({ "item_kinds": ["function"], "include_modules": false }),
    );
    assert!(has_notice(&notices, "request.params.item_kinds"));
    assert!(has_notice(&notices, "request.params.include_modules"));
    let rows_mb =
        run(json!({ "target": qn("demo"), "format": "rows", "max_bytes": 4096 })).unwrap();
    assert!(has_notice(&rows_mb, "request.params.max_bytes"));

    // Truncation sets PartialCoverage; broken file on disk falls back without failing.
    let (trunc, _) = outline(qn("demo"), json!({ "recursive": true, "max_bytes": 180 }));
    assert_eq!(meta(&trunc)["truncated"], true);
    assert!(
        trunc
            .diagnostics
            .iter()
            .any(|d| matches!(d, DiscoverDiagnostic::PartialCoverage { .. }))
    );

    std::fs::write(
        fx.root().join("demo/src/sub/leaf.rs"),
        "pub fn broken( { ???\n",
    )
    .unwrap();
    let (fb, fb_text) = outline(fp("demo/src/sub/leaf.rs"), json!({}));
    assert_eq!(
        meta(&fb)["parse_fallbacks"],
        json!(["demo/src/sub/leaf.rs"])
    );
    assert!(fb_text.contains("syn parse fallback (use workspace(read))"));
}
