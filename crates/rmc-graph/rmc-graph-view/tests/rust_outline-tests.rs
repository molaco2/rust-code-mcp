use super::*;

const SAMPLE_SRC: &str = r#"//! module doc
use std::collections::HashMap;
pub use crate::api::PublicThing;

/// doc stripped
#[derive(Debug, Clone)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WireEvent {
    Idle = 0,
    #[serde(rename = "tick")]
    Tick(u64),
    Data { #[serde(default)] id: String, raw: Vec<u8> },
}
#[derive(Debug)]
pub struct Config<T> where T: Clone {
    #[serde(rename = "max")]
    pub limit: usize,
    secret: T,
}
pub struct Wrapper<T>(#[serde(default)] pub T, u32) where T: Copy;
pub struct Marker;
#[repr(C)]
pub union RawBits { pub i: i64, pub f: f64 }
pub type Alias<T> = Result<T, String>;
pub const SMALL_LIMIT: usize = 64;
pub const HUGE_TABLE: &[u8] = &[
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
];
static PRIVATE_FLAG: bool = false;
pub trait Runner {
    type Output;
    const VERSION: u32 = 1;
    fn run(&self) -> Self::Output;
    fn hook(&self) { let _ = 1; }
}
impl<T: Clone> Config<T> {
    #[must_use]
    pub const fn new(limit: usize, secret: T) -> Self { Self { limit, secret } }
    pub async unsafe fn fetch(&self, key: &str) -> Option<usize> { let _ = key; Some(self.limit) }
    fn helper(&self) -> usize { self.limit }
}
impl<T: Clone> Runner for Config<T> {
    type Output = usize;
    fn run(&self) -> Self::Output { self.helper() }
}
struct PrivateOnly;
impl PrivateOnly { fn hidden(&self) {} }
impl PrivateOnly {}
impl std::fmt::Display for PrivateOnly {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("p") }
}
pub(crate) struct CrateScoped;
pub(super) fn super_visible() {}
pub(self) fn self_hidden() {}
impl Default for CrateScoped { fn default() -> Self { Self } }
pub mod nested {
    #![allow(unused)]
    pub fn visible() {
        #![allow(dead_code)]
        let _ = 1;
    }
    fn secret() {}
    #[cfg(all(test, feature = "extra"))]
    fn nested_test() {}
}
#[macro_export]
macro_rules! exported_mac { () => {}; }
macro_rules! local_mac { () => {}; }
#[cfg(not(test))]
pub fn prod_only() {}
#[cfg(test)]
mod unit_tests { #[test] fn inside_mod() {} }
#[test]
fn top_level_test() {}
"#;

fn opts(pub_only: bool, include_tests: bool, max_bytes: usize) -> RustOutlineOptions {
    RustOutlineOptions {
        pub_only,
        include_tests,
        max_bytes,
    }
}

fn check_parts(out: &str, present: &[&str], absent: &[&str]) {
    for needle in present {
        assert!(out.contains(needle), "missing `{needle}` in:\n{out}");
    }
    for needle in absent {
        assert!(!out.contains(needle), "unexpected `{needle}` in:\n{out}");
    }
}

#[test]
fn renders_items_attrs_fields_variants_impls_and_elides_bodies() {
    let out = render_rust_file_outline("src/lib.rs", SAMPLE_SRC, &RustOutlineOptions::default())
        .expect("render sample");
    assert!(
        out.starts_with("// === src/lib.rs (75 lines) ===\n"),
        "{out}"
    );
    check_parts(
        &out,
        &[
            "pub use crate::api::PublicThing; // #L3-L3",
            "#[derive(Debug, Clone)]\n#[serde(tag = \"kind\", rename_all = \"snake_case\")]\n#[non_exhaustive]\npub enum WireEvent { // #L6-L14",
            "Idle = 0,\n    #[serde(rename = \"tick\")]\n    Tick(u64),",
            "pub struct Config<T> where T: Clone { // #L15-L20\n    #[serde(rename = \"max\")]\n    pub limit: usize,\n    secret: T,",
            "pub struct Wrapper<T>(#[serde(default)] pub T, u32) where T: Copy; // #L21-L21",
            "pub struct Marker; // #L22-L22",
            "#[repr(C)]\npub union RawBits { // #L23-L24",
            "pub const SMALL_LIMIT: usize = 64; // #L26-L26",
            "pub const HUGE_TABLE: &[u8] = ...; // #L27-L29",
            "pub trait Runner { // #L31-L36",
            "fn run(&self) -> Self::Output; // #L34-L34",
            "fn hook(&self) { ... } // #L35-L35",
            "pub const fn new(limit: usize, secret: T) -> Self { ... } // #L38-L39",
            "pub async unsafe fn fetch(&self, key: &str) -> Option<usize> { ... } // #L40-L40",
            "impl<T: Clone> Runner for Config<T> { // #L43-L46",
            "impl PrivateOnly { // #L48-L48\n fn hidden(&self) { ... } // #L48-L48\n }",
            "pub mod nested { // #L57-L66",
            "pub fn visible() { ... } // #L59-L62",
            "#[macro_export]\nmacro_rules! exported_mac { ... } // #L67-L68",
            "pub fn prod_only() { ... } // #L70-L71",
        ],
        &[
            "use std::collections",
            "doc stripped",
            "let _ = key;",
            "17, 18",
            "unit_tests",
            "nested_test",
            "top_level_test",
        ],
    );
}

#[test]
fn pub_only_and_include_tests_filter_visibility_and_test_items() {
    let pub_out = render_rust_file_outline(
        "src/lib.rs",
        SAMPLE_SRC,
        &opts(true, false, DEFAULT_OUTLINE_MAX_BYTES),
    )
    .expect("pub_only");
    check_parts(
        &pub_out,
        &[
            "pub const fn new",
            "secret: T,",
            "Runner for Config<T>",
            "CrateScoped",
            "Default for CrateScoped",
            "pub(super) fn super_visible()",
            "exported_mac",
            "pub fn visible()",
        ],
        &[
            "PRIVATE_FLAG",
            "fn helper",
            "PrivateOnly",
            "Display for PrivateOnly",
            "self_hidden",
            "local_mac",
            "fn secret()",
        ],
    );

    let cfg_test_file = "#![cfg(test)]\npub fn test_only_helper() {}\n";
    let skipped =
        render_rust_file_outline("src/t.rs", cfg_test_file, &RustOutlineOptions::default())
            .expect("cfg test file skipped");
    assert_eq!(skipped, "// === src/t.rs (2 lines) ===");
    let included = render_rust_file_outline(
        "src/t.rs",
        cfg_test_file,
        &opts(false, true, DEFAULT_OUTLINE_MAX_BYTES),
    )
    .expect("cfg test file included");
    assert!(included.contains("pub fn test_only_helper() { ... } // #L2-L2"));

    let test_out = render_rust_file_outline(
        "src/lib.rs",
        SAMPLE_SRC,
        &opts(false, true, DEFAULT_OUTLINE_MAX_BYTES),
    )
    .expect("include_tests");
    check_parts(
        &test_out,
        &[
            "mod unit_tests {",
            "fn inside_mod() { ... }",
            "fn top_level_test() { ... }",
            "fn nested_test() { ... }",
        ],
        &[],
    );
}

#[test]
fn multi_file_outline_sorts_dedups_truncates_and_falls_back_on_bad_syntax() {
    let fx = crate::test_support::fixture();
    let root = fx.workspace_root.path();
    std::fs::write(root.join("src/a_good.rs"), "pub fn alpha() -> u8 { 1 }\n").unwrap();
    std::fs::write(root.join("src/b_broken.rs"), "pub fn broken( { ???\n").unwrap();
    std::fs::write(root.join("src/b_non_utf8.rs"), [0xff_u8, 0xfe, 0xfd]).unwrap();
    let giant: String = (0..20)
        .map(|i| format!("pub fn item_{i:02}(v: usize) -> usize {{ /* 🔥日本語 */ v + {i} }}\n"))
        .collect();
    std::fs::write(root.join("src/c_giant.rs"), giant).unwrap();

    let files = vec![
        "src/b_broken.rs".into(),
        "src/b_non_utf8.rs".into(),
        "src/b_missing.rs".into(),
        "src/a_good.rs".into(),
        "src/a_good.rs".into(),
    ];
    let full = render_rust_outline(&fx.snap, &files, &RustOutlineOptions::default()).unwrap();
    assert_eq!(
        (full.files_included, full.files_total, full.truncated),
        (4, 4, false)
    );
    assert_eq!(
        full.parse_fallbacks,
        vec!["src/b_broken.rs", "src/b_missing.rs", "src/b_non_utf8.rs"]
    );
    assert!(
        full.text.find("// === src/a_good.rs").unwrap()
            < full
                .text
                .find("// src/b_broken.rs: syn parse fallback (use workspace(read))")
                .unwrap()
    );
    assert!(full.text.contains("// src/b_missing.rs: read fallback"));
    assert!(full.text.contains("// src/b_non_utf8.rs: read fallback"));

    let multi = render_rust_outline(
        &fx.snap,
        &["src/a_good.rs".into(), "src/c_giant.rs".into()],
        &opts(false, false, 120),
    )
    .unwrap();
    assert_eq!(
        (multi.files_included, multi.files_total, multi.truncated),
        (1, 2, true)
    );
    assert!(multi.text.len() <= 120 && !multi.text.contains("c_giant.rs"));

    let utf8_file = "pub const TAG: &str = \"🔥日本語テスト\";\npub fn a() -> u8 { 1 }\n";
    std::fs::write(root.join("src/d_utf8.rs"), utf8_file).unwrap();
    for budget in [20, 35, 65, 180] {
        let single = render_rust_outline(
            &fx.snap,
            &["src/d_utf8.rs".into()],
            &opts(false, false, budget),
        )
        .unwrap();
        assert!(
            single.text.len() <= budget,
            "budget={budget}: {}",
            single.text
        );
        if budget == 35 {
            assert_eq!((single.files_included, single.truncated), (0, true));
            assert!(single.text.contains("truncated at max_bytes"));
        }
    }
    let single = render_rust_outline(
        &fx.snap,
        &["src/c_giant.rs".into()],
        &opts(false, false, 180),
    )
    .unwrap();
    assert_eq!(
        (single.files_included, single.files_total, single.truncated),
        (1, 1, true)
    );
    assert!(single.text.len() <= 180 && single.text.contains("truncated at max_bytes"));
}
