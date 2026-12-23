use std::fs;
use std::path::Path;

use serde_json::{Map, json};
use tempfile::TempDir;

use super::{
    PageContinuation, RefTarget, SessionState, StaleReason, StateError, StateStore,
    extract_outcome, plan_next, resolve_ref, target_to_fields,
};

fn test_dir() -> TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-data");
    fs::create_dir_all(&base).expect("create target/test-data");
    tempfile::tempdir_in(&base).expect("tempdir")
}

#[test]
fn extract_rows_from_discover_observe_workspace_and_codemap() {
    let tmp = test_dir();
    let f = tmp.path().join("src.rs");
    fs::write(&f, "fn main() {}\n").expect("write");
    let discover_raw = json!({
        "content": [{
            "type": "text",
            "text": json!({
                "data": { "candidates": [{ "qualified_name": "a::b", "file": "src.rs", "line_start": 1 }] },
                "page": { "next_cursor": "cur-1" }
            }).to_string()
        }]
    });
    let ext = extract_outcome(
        "discover",
        &json!({ "request": { "mode": "lookup", "params": { "name": "b" } } }),
        &discover_raw,
        tmp.path(),
        true,
    );
    assert_eq!(ext.rows.len(), 1);
    assert!(matches!(
        ext.next_page,
        Some(PageContinuation::Discover { .. })
    ));

    let ws_raw = json!({
        "content": [
            { "type": "text", "text": json!({ "matches": [{ "path": "src.rs", "line": 1, "preview": "fn main" }] }).to_string() },
            { "type": "text", "text": "1: fn main() {}" }
        ]
    });
    let ws_ext = extract_outcome("workspace", &json!({}), &ws_raw, tmp.path(), false);
    assert_eq!(ws_ext.rows.len(), 1);
    assert_eq!(ws_ext.text_block.as_deref(), Some("1: fn main() {}"));
}

#[test]
fn lookup_body_callers_transitions_and_freshness_validation() {
    let tmp = test_dir();
    let f = tmp.path().join("a.rs");
    fs::write(&f, "fn a() {}\n").expect("write");
    let mut st = SessionState::new(tmp.path(), "art-1");
    let ext = extract_outcome(
        "discover",
        &json!({}),
        &json!({
            "content": [{ "type": "text", "text": json!({
                "data": { "candidates": [
                    { "qualified_name": "c::one", "file": "a.rs", "line_start": 1 },
                    { "qualified_name": "c::two", "file": "a.rs", "line_start": 1 }
                ]}
            }).to_string() }]
        }),
        tmp.path(),
        false,
    );
    let cid = st.record_call("discover", &ext, 100);
    assert_eq!(cid, 1);
    let r2 = resolve_ref(&st, "@2", tmp.path(), "art-1", 110).expect("unknown freshness allowed");
    assert_eq!(r2.qualified_name.as_deref(), Some("c::two"));
    st.last_target = Some(r2);
    let last = resolve_ref(&st, "@last", tmp.path(), "art-1", 120).expect("@last");
    assert_eq!(last.qualified_name.as_deref(), Some("c::two"));
    let pinned = resolve_ref(&st, "@1:1", tmp.path(), "art-1", 120).expect("@1:1");
    assert_eq!(pinned.qualified_name.as_deref(), Some("c::one"));

    assert!(matches!(
        resolve_ref(&st, "@1", tmp.path(), "art-other", 120),
        Err(StateError::Stale(StaleReason::ArtifactMismatch))
    ));
    assert!(matches!(
        resolve_ref(&st, "@1", tmp.path(), "art-1", 100 + 90_000),
        Err(StateError::Stale(StaleReason::Expired))
    ));
    fs::write(&f, "fn a() { let x = 1; }\n").expect("modify file");
    assert!(matches!(
        resolve_ref(&st, "@1", tmp.path(), "art-1", 120),
        Err(StateError::Stale(StaleReason::FileChanged(_)))
    ));
}

#[test]
fn ambiguous_row_prefers_file_span_and_store_isolates_sessions() {
    let mut map = Map::new();
    let amb = RefTarget {
        qualified_name: Some("c::dup".into()),
        file: Some("src/lib.rs".into()),
        byte_start: Some(10),
        byte_end: Some(40),
        ambiguous: true,
        ..RefTarget::default()
    };
    target_to_fields(&amb, &mut map);
    assert_eq!(map["byte_start"], 10);
    assert!(map.get("qualified_name").is_none());

    let tmp = test_dir();
    let xdg = tmp.path().to_string_lossy().into_owned();
    let env = |k: &str| (k == "XDG_STATE_HOME").then(|| xdg.clone());
    let s1 = StateStore::open(tmp.path(), "a", Some("s1"), &env).expect("s1");
    let s2 = StateStore::open(tmp.path(), "a", Some("s2"), &env).expect("s2");
    let mut state = SessionState::new(tmp.path(), "a");
    state.last_target = Some(amb);
    s1.save(&state).expect("save s1");
    assert!(
        s1.load(tmp.path(), "a")
            .expect("load s1")
            .last_target
            .is_some()
    );
    assert!(
        s2.load(tmp.path(), "a")
            .expect("load s2")
            .last_target
            .is_none()
    );
}

#[test]
fn continuation_contracts_respect_privacy_and_from_save() {
    let tmp = test_dir();
    let mut st = SessionState::new(tmp.path(), "a");
    let ext = extract_outcome(
        "discover",
        &json!({ "request": { "mode": "by_content", "params": { "query": "secret" } } }),
        &json!({ "content": [{ "type": "text", "text": json!({ "page": { "next_cursor": "c1" } }).to_string() }] }),
        tmp.path(),
        false,
    );
    st.record_call("discover", &ext, 10);
    assert!(matches!(
        plan_next(&st, "discover", None, tmp.path()),
        Err(StateError::QueryNotPersisted)
    ));
    let save_path = tmp.path().join("001-discover.json");
    fs::write(
        &save_path,
        json!({
            "arguments": { "request": { "mode": "by_content", "params": { "query": "secret" } } },
            "response": { "content": [{ "type": "text", "text": json!({ "page": { "next_cursor": "c1" } }).to_string() }] }
        })
        .to_string(),
    )
    .expect("write save");
    let planned = plan_next(&st, "discover", Some(&save_path), tmp.path()).expect("from save");
    assert!(matches!(
        planned,
        PageContinuation::Discover {
            request: Some(_),
            ..
        }
    ));
}

#[test]
fn snapshot_freshness_stale_answer_and_workspace_mismatch_enforced() {
    let tmp = test_dir();
    let other = test_dir();
    let mut st = SessionState::new(tmp.path(), "art-1");
    let make_resp = |snap: &str, stale: bool| {
        let diags = if stale {
            json!([{ "kind": "stale_answer", "message": "stale", "snapshot_fingerprint": snap }])
        } else {
            json!([])
        };
        json!({
            "content": [{
                "type": "text",
                "text": json!({
                    "diagnostics": diags,
                    "data": {
                        "coverage": { "snapshot_fingerprint": snap },
                        "candidates": [{ "qualified_name": "a::b" }]
                    }
                }).to_string()
            }]
        })
    };
    let ext1 = extract_outcome(
        "discover",
        &json!({}),
        &make_resp("snap-1", false),
        tmp.path(),
        false,
    );
    st.record_call("discover", &ext1, 100);
    assert!(resolve_ref(&st, "@1", tmp.path(), "art-1", 105).is_ok());

    let ext2 = extract_outcome(
        "discover",
        &json!({}),
        &make_resp("snap-2", false),
        tmp.path(),
        false,
    );
    st.record_call("discover", &ext2, 110);
    assert!(matches!(
        resolve_ref(&st, "@1:1", tmp.path(), "art-1", 115),
        Err(StateError::Stale(StaleReason::SnapshotMismatch))
    ));
    assert!(resolve_ref(&st, "@2:1", tmp.path(), "art-1", 115).is_ok());

    let ext3 = extract_outcome(
        "discover",
        &json!({}),
        &make_resp("snap-2", true),
        tmp.path(),
        false,
    );
    st.record_call("discover", &ext3, 120);
    assert!(matches!(
        resolve_ref(&st, "@3:1", tmp.path(), "art-1", 125),
        Err(StateError::Stale(StaleReason::StaleAnswer))
    ));
    assert!(matches!(
        resolve_ref(&st, "@2:1", other.path(), "art-1", 125),
        Err(StateError::Stale(StaleReason::WorkspaceMismatch))
    ));
}

#[test]
fn observe_next_step_codemap_nodes_and_invalid_refs_behave_deterministically() {
    let tmp = test_dir();
    let obs_raw = json!({
        "content": [{
            "type": "text",
            "text": json!({
                "data": {
                    "callgraph": {
                        "callers": [{ "qualified_name": "c::caller", "node_id": "deadbeef" }],
                        "callees": [{ "qualified_name": "c::callee" }]
                    },
                    "next_step": { "workspace": ".", "request": { "lens": "show_callers", "params": { "offset": 10 } } }
                }
            }).to_string()
        }]
    });
    let ext = extract_outcome(
        "observe",
        &json!({ "request": { "lens": "show_callers" } }),
        &obs_raw,
        tmp.path(),
        false,
    );
    assert_eq!(ext.rows.len(), 2);
    assert_eq!(ext.rows[0].section.as_deref(), Some("callers"));
    assert_eq!(ext.rows[1].section.as_deref(), Some("callees"));
    assert!(matches!(
        ext.next_page,
        Some(PageContinuation::ObserveNextStep { .. })
    ));

    let mut st = SessionState::new(tmp.path(), "art-1");
    assert!(matches!(
        resolve_ref(&st, "@1", tmp.path(), "art-1", 10),
        Err(StateError::NoResultSet)
    ));
    assert!(matches!(
        resolve_ref(&st, "@last", tmp.path(), "art-1", 10),
        Err(StateError::NoLastTarget)
    ));
    st.record_call("observe", &ext, 10);
    assert!(matches!(
        resolve_ref(&st, "@0", tmp.path(), "art-1", 15),
        Err(StateError::RowOutOfRange { .. })
    ));
    assert!(matches!(
        resolve_ref(&st, "@9", tmp.path(), "art-1", 15),
        Err(StateError::RowOutOfRange { .. })
    ));
    assert!(matches!(
        resolve_ref(&st, "@abc", tmp.path(), "art-1", 15),
        Err(StateError::InvalidRef(_))
    ));
    let planned = plan_next(&st, "observe", None, tmp.path()).expect("next_step");
    let next_req = super::continuation_request(&planned, tmp.path());
    assert_eq!(next_req["request"]["params"]["offset"], 10);
    assert!(matches!(
        plan_next(&st, "discover", None, tmp.path()),
        Err(StateError::NoContinuation("discover"))
    ));
}

#[test]
fn last_target_enforces_ttl_snapshot_and_for_disk_strips_repl_queries() {
    let tmp = test_dir();
    let mut st = SessionState::new(tmp.path(), "art-1");
    let raw = json!({
        "content": [{
            "type": "text",
            "text": json!({
                "data": {
                    "coverage": { "snapshot_fingerprint": "snap-1" },
                    "candidates": [{ "qualified_name": "demo::Item" }]
                },
                "page": { "next_cursor": "cur-repl" }
            }).to_string()
        }]
    });
    let req = json!({ "request": { "mode": "lookup", "params": { "name": "secret_q" } } });
    let ext = extract_outcome("discover", &req, &raw, tmp.path(), true);
    st.record_call("discover", &ext, 1_000);
    let picked = resolve_ref(&st, "@1", tmp.path(), "art-1", 1_005).expect("pick");
    st.last_target = Some(picked);

    // @last is valid while fresh and matching snapshot, but fails after 24h TTL.
    assert!(resolve_ref(&st, "@last", tmp.path(), "art-1", 1_010).is_ok());
    assert!(matches!(
        resolve_ref(
            &st,
            "@last",
            tmp.path(),
            "art-1",
            1_000 + super::STATE_TTL_SECS + 1
        ),
        Err(StateError::Stale(StaleReason::Expired))
    ));

    // In-memory REPL state retains query, while for_disk(false) strips it.
    assert!(plan_next(&st, "discover", None, tmp.path()).is_ok());
    let disk_private = st.for_disk(false);
    assert!(matches!(
        plan_next(&disk_private, "discover", None, tmp.path()),
        Err(StateError::QueryNotPersisted)
    ));
    assert!(plan_next(&st.for_disk(true), "discover", None, tmp.path()).is_ok());

    // A newer snapshot invalidates @last and an unpaged discover clears last_page.
    let raw2 = json!({
        "content": [{ "type": "text", "text": json!({ "data": { "coverage": { "snapshot_fingerprint": "snap-2" } } }).to_string() }]
    });
    st.record_call(
        "discover",
        &extract_outcome("discover", &json!({}), &raw2, tmp.path(), false),
        1_020,
    );
    assert!(matches!(
        resolve_ref(&st, "@last", tmp.path(), "art-1", 1_025),
        Err(StateError::Stale(StaleReason::SnapshotMismatch))
    ));
    assert!(matches!(
        plan_next(&st, "discover", None, tmp.path()),
        Err(StateError::NoContinuation("discover"))
    ));

    // Nested callers_page.next_step (wrapped in {tool, arguments}) is captured and
    // unwrapped.
    let raw_callers = json!({
        "content": [{ "type": "text", "text": json!({
            "data": { "callgraph": { "callers_page": {
                "next_step": { "tool": "observe", "arguments": { "workspace": ".", "request": { "lens": "show_callers", "params": { "offset": 1 } } } }
            } } }
        }).to_string() }]
    });
    let ext_c = extract_outcome(
        "observe",
        &json!({ "request": { "lens": "show_callers" } }),
        &raw_callers,
        tmp.path(),
        false,
    );
    st.record_call("observe", &ext_c, 1_030);
    let p = plan_next(&st, "observe", None, tmp.path()).expect("callers next_step");
    let req_c = super::continuation_request(&p, tmp.path());
    assert_eq!(req_c["request"]["params"]["offset"], 1);
    assert!(req_c.get("tool").is_none());
}
