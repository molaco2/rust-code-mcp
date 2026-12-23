use super::*;

fn kind_of(path: &str) -> Option<(&'static str, bool)> {
    classify_channel_path(path).map(|class| (class.kind, class.bounded))
}

#[test]
fn channel_paths_preserve_existing_classification() {
    assert_eq!(
        kind_of("tokio::sync::mpsc::channel"),
        Some(("tokio_mpsc", true))
    );
    assert_eq!(
        kind_of("std::sync::mpsc::channel"),
        Some(("std_mpsc", false))
    );
    assert_eq!(
        kind_of("crossbeam_channel::unbounded"),
        Some(("crossbeam_unbounded", false))
    );
    assert_eq!(kind_of("tokio::time::sleep"), None);
}

/// On-point slice 5 (defect `06 I-1`): `oneshot` is a bounded channel of one value.
#[test]
fn a_oneshot_channel_is_bounded_with_one_slot() {
    assert_eq!(
        classify_channel_path("tokio::sync::oneshot::channel"),
        Some(ChannelClass {
            kind: "tokio_oneshot",
            bounded: true,
            capacity: ChannelCapacity::Fixed(1),
        })
    );
    assert_eq!(
        kind_of("tokio::sync::broadcast::channel"),
        Some(("tokio_broadcast", true))
    );
}

fn scope_of(source: &str) -> UseScope {
    let file = syn::parse_file(source).expect("parse");
    UseScope::of_items(&file.items, false)
}

fn written(path: &str) -> Vec<String> {
    path.split("::").map(str::to_owned).collect()
}

/// On-point slice 5 (defect `06 I-1`): a written path is read through the `use` imports in scope:
/// a module import, a group, a rename, and a glob.
#[test]
fn a_written_channel_path_is_read_through_the_use_imports() {
    let scope = scope_of(
        "use tokio::sync::{mpsc, oneshot as once}; use std::sync::mpsc::sync_channel; use flume::*;",
    );
    let scopes = [scope];
    let full = |path: &str| expanded_paths(&scopes, &written(path));
    assert_eq!(full("mpsc::channel")[0], "tokio::sync::mpsc::channel");
    assert_eq!(full("once::channel")[0], "tokio::sync::oneshot::channel");
    assert_eq!(full("sync_channel")[0], "std::sync::mpsc::sync_channel");
    assert!(full("bounded").contains(&"flume::bounded".to_string()));
    // The path as written is always the last candidate.
    assert_eq!(
        full("tokio::sync::mpsc::unbounded_channel")
            .last()
            .map(String::as_str),
        Some("tokio::sync::mpsc::unbounded_channel")
    );
}

/// A module does not see the imports of the module around it, except through `use super::*`.
#[test]
fn a_child_module_sees_outer_imports_only_through_super_glob() {
    let outer = scope_of("use tokio::sync::mpsc;");
    let closed = UseScope::of_items(&[], false);
    assert_eq!(
        expanded_paths(
            &[scope_of("use tokio::sync::mpsc;"), closed],
            &written("mpsc::channel")
        ),
        ["mpsc::channel"]
    );
    let open = scope_of("use super::*;");
    assert_eq!(
        expanded_paths(&[outer, open], &written("mpsc::channel"))[0],
        "tokio::sync::mpsc::channel"
    );
}

#[test]
fn channel_prefilter_covers_every_known_path_constructor_and_alias() {
    for path in KNOWN_CHANNEL_PATHS {
        assert!(
            classify_channel_path(path).is_some(),
            "KNOWN_CHANNEL_PATHS entry must classify: {path}"
        );
        assert!(
            source_may_contain_channel(path),
            "full channel path must pass pre-filter: {path}"
        );
        let leaf = path.rsplit("::").next().expect("leaf segment");
        assert!(
            source_may_contain_channel(leaf),
            "channel leaf must pass pre-filter: {leaf}"
        );
    }
    for ctor in [
        "channel",
        "sync_channel",
        "bounded",
        "unbounded",
        "unbounded_channel",
    ] {
        assert!(is_channel_constructor_name(ctor), "{ctor}");
        assert!(source_may_contain_channel(ctor), "{ctor}");
    }
    for alias_source in [
        "use flume::unbounded as mk; fn f() { mk::<u8>(); }",
        "use flume::bounded as mk; fn f() { mk::<u8>(4); }",
        "use crossbeam_channel::unbounded as cb; fn f() { cb::<u8>(); }",
        "use crossbeam_channel::bounded as cb; fn f() { cb::<u8>(8); }",
        "use std::sync::mpsc::sync_channel as sc; fn f() { sc::<u8>(1); }",
        "use tokio::sync::oneshot; fn f() { oneshot::channel::<u8>(); }",
        "use tokio::sync::broadcast; fn f() { broadcast::channel::<u8>(4); }",
        "use tokio::sync::watch; fn f() { watch::channel(0u8); }",
    ] {
        assert!(
            source_may_contain_channel(alias_source),
            "alias/import form must pass pre-filter: {alias_source}"
        );
    }
    assert!(!source_may_contain_channel(
        "pub fn add(a: u32, b: u32) -> u32 { a + b }"
    ));
}
